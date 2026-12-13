//! Opt-in world-space developer overlays.

#[cfg(feature = "physics-2d")]
pub use nara_physics2d::{
    PhysicsDebugDraw2dConfig, PhysicsDebugDraw2dPlugin, draw_physics_world_2d,
};
#[cfg(feature = "physics-3d")]
pub use nara_physics3d::{
    PhysicsDebugDraw3dConfig, PhysicsDebugDraw3dPlugin, draw_physics_world_3d,
};
pub use nara_render_core::{
    DebugDraw2d, DebugDraw3d, DebugDrawDeveloperSet, DebugDrawLayers, DeveloperDebugGeometry,
    gpu::DebugDrawPlugin,
};

#[cfg(all(feature = "debug-hud", any(feature = "render-3d", feature = "nav-3d")))]
mod developer;
#[cfg(all(feature = "debug-hud", any(feature = "render-3d", feature = "nav-3d")))]
pub(crate) use developer::DeveloperGeometryPlugin;
