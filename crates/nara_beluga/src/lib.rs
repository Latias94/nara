//! Optional pure-Rust Beluga 2D/2.5D skeletal and parametric animation bridge for Nara.
//!
//! Install [`BelugaPlugins`] (or [`BelugaSimPlugin`] alone for headless authoritative servers)
//! and spawn [`BelugaSim`] alongside [`BelugaPresentation`] to drive deterministic Tier 1
//! simulation in [`nara_app::CoreStage::FixedUpdate`] and publish Tier 2 visual spring poses into
//! [`nara_render_data::DynamicMesh2d`] in [`nara_app::CoreStage::PostUpdate`].
#![forbid(unsafe_code)]

pub use beluga_core;
pub use beluga_core::{
    BreathController, ExpressionBlend, EyeBlinkController, LipSyncController, LookAtController,
};

mod asset;
mod mesh;
mod player;
mod socket;

pub use asset::*;
pub use mesh::*;
pub use player::*;
pub use socket::*;

#[cfg(test)]
mod tests;
