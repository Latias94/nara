//! Transport-independent `nara.net.v1` replication and deterministic fixed-step rollback.
//!
//! Hosts exchange byte packets using a transport of their choice. Register only the data a
//! peer is allowed to receive. Use `ecs` for typed application to a Nara world, and `rollback`
//! to drive an app's fixed schedules with delayed and predicted inputs.
#![forbid(unsafe_code)]

pub mod codec;
mod error;
pub mod protocol;
pub mod replication;
#[cfg(feature = "rollback")]
pub mod rollback;
pub mod sim_transport;
pub mod transport;

pub use error::NetError;
pub use protocol::{
    NET_PROTOCOL_DOMAIN, NET_PROTOCOL_VERSION, NetClientId, NetComponentId, NetDecodeLimits,
    NetEntityId, NetGeneration, NetHandshake, NetMessage, NetPacket, NetSessionId, NetTick,
};

/// Common rollback types for fixed simulation and shared-world presentation.
#[cfg(feature = "rollback")]
pub mod prelude {
    pub use crate::rollback::{
        RollbackConfig, RollbackDriver, RollbackLocal, RollbackSession, RollbackTracked,
        RollbackWorldRunner,
    };
}
