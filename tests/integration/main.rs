#[cfg(all(
    feature = "audio",
    any(feature = "camera-rig-2d", feature = "camera-rig-3d")
))]
mod atmosphere_music;
#[cfg(all(
    any(target_os = "linux", target_os = "macos", windows),
    feature = "scene-cook",
    feature = "presentation-2d",
    feature = "presentation-ui",
    feature = "render-3d",
    feature = "physics-2d",
    feature = "physics-3d",
    feature = "audio-occlusion-3d",
    feature = "camera-rig-2d",
    feature = "camera-rig-3d",
    feature = "picking-3d",
))]
mod builtin_schema_round_trip;
#[cfg(all(
    feature = "desktop-winit",
    any(feature = "presentation-2d", feature = "render-3d"),
    not(target_family = "wasm")
))]
mod camera_post_process;
#[cfg(feature = "ui-source")]
mod first_game_bundle;
#[cfg(feature = "gpu-timestamps")]
mod gpu_profiling_api;
#[cfg(all(
    any(target_os = "linux", target_os = "macos", windows),
    feature = "scene-hot-reload",
    feature = "presentation-2d",
    feature = "physics-2d",
    feature = "nav-2d"
))]
mod hot_reload_2d;
#[cfg(all(
    feature = "presentation-ui",
    feature = "render-wgpu",
    not(target_family = "wasm")
))]
mod ordered_hierarchy;
#[cfg(feature = "runtime-core")]
mod plugins;
#[cfg(all(
    any(target_os = "linux", target_os = "macos", windows),
    feature = "nav-bake-3d",
    feature = "physics-3d",
    feature = "render-3d",
    feature = "scene-cook",
))]
mod relay_vault_editor;
#[cfg(all(feature = "runtime-core", not(target_family = "wasm")))]
mod scene_physics;
#[cfg(feature = "shader-wesl")]
mod shader_wesl_profile;
#[cfg(all(feature = "physics-2d", feature = "physics-3d"))]
mod shared_collision_events;
#[cfg(feature = "runtime-core")]
mod spatial_schedules;
#[cfg(all(feature = "full-3d", not(target_family = "wasm")))]
mod wave21b_world_vfx_interop;
#[cfg(all(feature = "runtime-input", feature = "render-wgpu"))]
mod window_input_order;
#[cfg(feature = "runtime-window")]
mod window_surface_retirement;
