//! Whitelisted Schema values replicated against acknowledged per-client baselines.

mod client;
#[cfg(feature = "ecs")]
mod ecs;
#[cfg(feature = "ecs")]
mod ecs_server;
mod interest;
mod interpolation;
mod registry;
mod server;
mod snapshot;

pub use client::{ClientReplicator, ReplicationApplyOutcome, ReplicationDeltaSummary};
#[cfg(feature = "ecs")]
pub use ecs::{EcsClientReplicator, NetEntityMap};
#[cfg(feature = "ecs")]
pub use ecs_server::{EcsServerReplicator, Replicated};
pub use interest::{InterestFilter, ReplicationEntity, ReplicationPosition};
pub use interpolation::{Interpolate, InterpolationBuffer};
pub use registry::ReplicationRegistry;
#[cfg(feature = "rollback")]
pub(crate) use registry::encode_value;
pub use server::ServerReplicator;
pub use snapshot::{
    NetComponentPayload, NetComponentRemoval, NetDelta, NetEntityKey, NetEntitySnapshot,
    NetSnapshot,
};
