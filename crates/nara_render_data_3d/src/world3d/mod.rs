//! Shared world authoring data and CPU surface evaluation.

pub mod biome_scatter;
pub use biome_scatter::*;
mod buoyancy;
mod interactors;
mod ocean;
mod surface_eval;
// Water-2A
mod underwater;
mod volumetrics;
mod water;

pub use buoyancy::*;
pub use interactors::*;
pub use ocean::*;
pub use surface_eval::*;
// Water-2A
pub use underwater::*;
pub use volumetrics::*;
pub use water::*;

// Water-2B
mod hull;
mod shallow_water;
mod wake;
mod waterfall;
pub use hull::*;
pub use shallow_water::*;
pub use wake::*;
pub use waterfall::*;

const GRAVITY: f32 = 9.81;
