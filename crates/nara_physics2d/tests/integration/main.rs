#![cfg(any(feature = "rapier", feature = "baryx"))]

#[cfg(feature = "baryx")]
mod baryx_parity;
mod contacts;
#[cfg(feature = "debug-draw")]
mod debug_draw;
mod derive_contracts;
mod fixed_physics;
mod headless_simulation;
mod interpolation;
mod modeling;
mod motor;
mod one_way_and_areas;
#[cfg(feature = "scene-runtime")]
mod partition_migration;
mod physics_parity;
mod platformer;
mod soak;
mod stateless_character;
mod stateless_geometry;
mod stateless_scene;
