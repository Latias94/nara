#![forbid(unsafe_code)]
//! Deterministic gameplay contracts with independent runtime and content tooling opt-ins.
//!
//! A host projects fixed input, contacts and nearby targets into [GameplayTickInput].
//! Catalog and state identities are portable across worlds. Only the host dispatches
//! presentation intents and confirms irreversible effects.
//!
//! Stage 0 exposes the shared types and checked math. Simulation, content codecs and
//! host installation reject use until their implementations land.

pub mod actor_clock;
pub mod attributes;
#[cfg(all(
    feature = "authoring",
    any(target_os = "linux", target_os = "macos", windows)
))]
pub mod authoring;
pub mod combat;
pub mod commands;
pub mod contracts;
#[cfg(all(
    feature = "cook",
    any(target_os = "linux", target_os = "macos", windows)
))]
pub mod cook;
pub mod effects;
pub mod error;
pub mod fixture;
pub mod input_buffer;
pub mod interaction;
pub mod limits;
pub mod math;
#[cfg(feature = "runtime")]
pub mod observation;
pub mod outputs;
#[cfg(feature = "rollback")]
pub mod rollback;
#[cfg(feature = "runtime")]
pub mod runtime;
pub mod sim;
#[cfg(feature = "rollback")]
pub mod snapshot;
pub mod spec;
pub mod state;
pub mod tags;
#[cfg(feature = "cooked")]
pub mod wire;

#[cfg(all(
    feature = "authoring",
    any(target_os = "linux", target_os = "macos", windows)
))]
pub use authoring::*;
pub use commands::*;
pub use contracts::*;
#[cfg(all(
    feature = "cook",
    any(target_os = "linux", target_os = "macos", windows)
))]
pub use cook::*;
pub use error::*;
pub use limits::*;
pub use math::*;
#[cfg(feature = "runtime")]
pub use observation::*;
pub use outputs::*;
#[cfg(feature = "rollback")]
pub use rollback::*;
#[cfg(feature = "runtime")]
pub use runtime::*;
pub use sim::*;
#[cfg(feature = "rollback")]
pub use snapshot::*;
pub use spec::*;
pub use state::*;
#[cfg(feature = "cooked")]
pub use wire::{decode_cooked, encode_cooked, validate_cooked};
