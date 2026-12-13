use serde::{Deserialize, Serialize};

use crate::{
    NetError,
    replication::{NetDelta, NetSnapshot},
};

pub const NET_PROTOCOL_VERSION: u16 = 1;
pub const NET_PROTOCOL_DOMAIN: &str = "nara.net.v1";

macro_rules! net_id {
    ($name:ident, $ty:ty) => {
        #[derive(
            Clone,
            Copy,
            Debug,
            Default,
            PartialEq,
            Eq,
            PartialOrd,
            Ord,
            Hash,
            Serialize,
            Deserialize,
        )]
        #[serde(transparent)]
        pub struct $name(pub $ty);
    };
}

net_id!(NetEntityId, u64);
net_id!(NetGeneration, u32);
net_id!(NetTick, u64);
net_id!(NetSessionId, u64);
net_id!(NetClientId, u32);
net_id!(NetComponentId, u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetHandshake {
    pub protocol_version: u16,
    pub session_id: NetSessionId,
    pub registry_hash: [u8; 32],
}

impl NetHandshake {
    pub const fn new(session_id: NetSessionId, registry_hash: [u8; 32]) -> Self {
        Self {
            protocol_version: NET_PROTOCOL_VERSION,
            session_id,
            registry_hash,
        }
    }

    pub fn verify(&self, peer: &Self) -> Result<(), NetError> {
        check_version(peer.protocol_version)?;
        self.check_session(peer.session_id)?;
        if peer.registry_hash != self.registry_hash {
            return Err(NetError::SchemaHashMismatch {
                expected: self.registry_hash,
                received: peer.registry_hash,
            });
        }
        Ok(())
    }

    pub(crate) fn check_session(&self, received: NetSessionId) -> Result<(), NetError> {
        if self.session_id != received {
            return Err(NetError::SessionMismatch {
                expected: self.session_id,
                received,
            });
        }
        Ok(())
    }
}

pub(crate) fn check_version(received: u16) -> Result<(), NetError> {
    if received != NET_PROTOCOL_VERSION {
        return Err(NetError::ProtocolMismatch {
            received,
            expected: NET_PROTOCOL_VERSION,
        });
    }
    Ok(())
}

/// Declaration order gives the Postcard v1 tags. Transport adds its own delivery metadata.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub enum NetMessage {
    Handshake(NetHandshake),
    Snapshot(NetSnapshot),
    Delta(NetDelta),
    Ack(NetTick),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct NetPacket {
    pub session_id: NetSessionId,
    pub message: NetMessage,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NetDecodeLimits {
    pub max_packet_bytes: usize,
    pub max_entities: usize,
    pub max_components_per_entity: usize,
    /// Covers the whole encoded component, including any packed arrays and byte fields.
    pub max_component_bytes: usize,
    /// Per-session generation tracking, including IDs that have left interest.
    pub max_known_entities: usize,
}

impl Default for NetDecodeLimits {
    fn default() -> Self {
        Self {
            max_packet_bytes: 1024 * 1024,
            max_entities: 4096,
            max_components_per_entity: 64,
            max_component_bytes: 64 * 1024,
            max_known_entities: 65_536,
        }
    }
}

pub(crate) fn cap(kind: &'static str, actual: usize, limit: usize) -> Result<(), NetError> {
    if actual > limit {
        return Err(NetError::BudgetExceeded {
            kind,
            actual,
            limit,
        });
    }
    Ok(())
}
