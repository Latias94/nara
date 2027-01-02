//! Shared world authoring data and CPU surface evaluation.

pub mod biome_scatter;
pub use biome_scatter::*;
mod buoyancy;
mod interactors;
mod ocean;
mod surface_eval;
mod volumetrics;
mod water;

pub use buoyancy::*;
pub use interactors::*;
pub use ocean::*;
pub use surface_eval::*;
pub use volumetrics::*;
pub use water::*;

const GRAVITY: f32 = 9.81;
