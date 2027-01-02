#[cfg(feature = "render")]
mod atmosphere;
#[cfg(all(feature = "render", not(target_family = "wasm")))]
mod clouds_reflection;
mod ergonomics;
#[cfg(all(feature = "render", not(target_family = "wasm")))]
mod foliage_craft_gpu;
mod foliage_trees;
#[cfg(feature = "physics")]
mod headless_simulation;
mod heightfield;
mod heightfield_sources;
mod hydrology;
mod interactors;
mod modular_kit_and_terrain_brush;
mod ocean_volumetrics;
mod phenology;
#[cfg(feature = "physics")]
mod physics;
#[cfg(all(feature = "render", not(target_family = "wasm")))]
mod render_gpu;
#[cfg(all(feature = "render", not(target_family = "wasm")))]
mod shared_shader_math;
#[cfg(all(feature = "render", not(target_family = "wasm")))]
mod surface_terrain;
#[cfg(all(feature = "render", not(target_family = "wasm")))]
mod terrain_textures;
#[cfg(all(feature = "render", not(target_family = "wasm")))]
mod tree_wind;
#[cfg(all(feature = "render", not(target_family = "wasm")))]
mod volumetric_coupling;
mod volumetric_fog;
#[cfg(all(feature = "render", not(target_family = "wasm")))]
mod water_lighting;
mod water_ocean_10c;
// Water-2B
#[cfg(all(feature = "render", not(target_family = "wasm")))]
mod shallow_water_2b;
#[cfg(all(feature = "render", not(target_family = "wasm")))]
mod water_shoaling_wetness_2b;
#[cfg(all(feature = "render", not(target_family = "wasm")))]
mod water_wake_2b;
// Water-2A
#[cfg(all(feature = "render", not(target_family = "wasm")))]
mod water_underwater_2a;
