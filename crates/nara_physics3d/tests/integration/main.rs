#![cfg(any(feature = "rapier", feature = "baryx"))]

mod backend_contracts;
#[cfg(feature = "baryx")]
mod baryx_parity;
mod character;
mod chunk_seams;
mod contacts;
#[cfg(feature = "debug-draw")]
mod debug_draw;
mod fixed_physics;
mod interpolation;
mod modeling;
#[cfg(feature = "scene-runtime")]
mod partition_migration;
mod physics_areas;
mod queries;
#[cfg(feature = "ragdoll")]
mod ragdoll;
#[cfg(feature = "ragdoll")]
mod retarget;
mod soak;
mod stateless_scene;
mod vehicle;
mod world_origin;
