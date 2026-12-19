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
#[cfg(not(target_family = "wasm"))]
pub mod udp;

#[cfg(not(target_family = "wasm"))]
pub use udp::{UdpConfig, UdpPeerTransport, UdpServerHub, UdpTransportStats};

pub use error::NetError;
pub use protocol::{
    NET_PROTOCOL_DOMAIN, NET_PROTOCOL_VERSION, NetClientId, NetComponentId, NetDecodeLimits,
    NetEntityId, NetGeneration, NetHandshake, NetMessage, NetPacket, NetSessionId, NetTick,
};

/// Common transports and fixed simulation types.
pub mod prelude {
    #[cfg(feature = "rollback")]
    pub use crate::rollback::{
        RollbackAdmissionPolicy, RollbackConfig, RollbackDriver, RollbackLocal, RollbackPlan,
        RollbackPlanAudit, RollbackSession, RollbackTracked, RollbackWorldRunner,
    };
    pub use crate::transport::{NetChannel, NetTransport, TransportPacket};
    #[cfg(not(target_family = "wasm"))]
    pub use crate::{UdpConfig, UdpPeerTransport, UdpServerHub, UdpTransportStats};
}
