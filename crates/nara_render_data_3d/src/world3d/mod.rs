//! Shared world authoring data and CPU surface evaluation.

mod interactors;
mod ocean;
mod surface_eval;
mod volumetrics;
mod water;

pub use interactors::*;
pub use ocean::*;
pub use surface_eval::*;
pub use volumetrics::*;
pub use water::*;

const GRAVITY: f32 = 9.81;
