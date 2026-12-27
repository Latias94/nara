use thiserror::Error;

use crate::{NetComponentId, NetEntityId, NetGeneration, NetSessionId, NetTick};

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum NetError {
    #[cfg(not(target_family = "wasm"))]
    #[error("UDP transport error: {0}")]
    Udp(#[from] std::io::Error),
    #[error("protocol version {received} does not match version {expected}")]
    ProtocolMismatch { received: u16, expected: u16 },
    #[error(
        "the peer's replication schema hash differs (expected {expected:02x?}, got {received:02x?})"
    )]
    SchemaHashMismatch {
        expected: [u8; 32],
        received: [u8; 32],
    },
    #[error("session {received:?} does not match {expected:?}")]
    SessionMismatch {
        received: NetSessionId,
        expected: NetSessionId,
    },
    #[error("the peer must complete the handshake before exchanging replication state")]
    HandshakeRequired,
    #[error("{kind} count or size {actual} exceeds limit {limit}")]
    BudgetExceeded {
        kind: &'static str,
        actual: usize,
        limit: usize,
    },
    #[error("invalid or conflicting network entity {id:?}")]
    InvalidEntity { id: NetEntityId },
    #[cfg(feature = "ecs")]
    #[error("cannot retire replica ancestor of {entity:?}: {reason}")]
    ReplicaPromotion {
        entity: nara_ecs::Entity,
        reason: &'static str,
    },
    #[error("invalid generation {generation:?} for network entity {id:?}")]
    InvalidGeneration {
        id: NetEntityId,
        generation: NetGeneration,
    },
    #[error("unregistered network component {0:?}")]
    UnknownComponent(NetComponentId),
    #[error("network component {0:?} occurs more than once for one entity")]
    DuplicateComponent(NetComponentId),
    #[error("component schema identifier already belongs to another type: {0}")]
    ComponentIdConflict(&'static str),
    #[error("baseline tick {0:?} is unavailable")]
    MissingBaseline(NetTick),
    #[error("stale or out-of-order packet {received:?} with current tick {current:?}")]
    StalePacket { received: NetTick, current: NetTick },
    #[error("tick {tick:?} is outside the rollback window starting at {oldest:?}")]
    RollbackWindowExceeded { tick: NetTick, oldest: NetTick },
    #[cfg(feature = "rollback")]
    #[error("input tick {tick:?} is beyond the receive window ending at {newest:?}")]
    FutureInput { tick: NetTick, newest: NetTick },
    #[cfg(feature = "rollback")]
    #[error("unknown rollback input seat {0:?}")]
    InvalidSeat(nara_input::InputSeatId),
    #[cfg(feature = "rollback")]
    #[error("conflicting confirmed input for seat {seat:?} at {tick:?}")]
    ConflictingInput {
        seat: nara_input::InputSeatId,
        tick: NetTick,
    },
    #[cfg(feature = "rollback")]
    #[error("checkpoint entity {0:?} is no longer alive in the simulation world")]
    MissingCheckpointEntity(nara_ecs::Entity),
    #[cfg(feature = "rollback")]
    #[error("checkpoint could not restore component {component} on entity {entity:?}")]
    ComponentRestoreMismatch {
        entity: nara_ecs::Entity,
        component: &'static str,
    },
    #[cfg(feature = "rollback")]
    #[error("rollback admission rejected by {policy:?} policy: {audit}")]
    RollbackAdmissionRejected {
        policy: crate::rollback::RollbackAdmissionPolicy,
        audit: Box<crate::rollback::RollbackPlanAudit>,
    },
    #[cfg(feature = "rollback")]
    #[error("rollback has no checkpoint support for the installed resource {0}{help}", help = rollback_resource_help(.0))]
    UnsupportedRollbackResource(&'static str),
    #[cfg(feature = "rollback")]
    #[error(transparent)]
    PendingInput(#[from] nara_input::PendingInputLimitExceeded),
    #[cfg(feature = "rollback")]
    #[error(transparent)]
    App(#[from] nara_app::PluginError),
    #[cfg(feature = "rollback")]
    #[error(transparent)]
    Digest(#[from] nara_input::replay::CanonicalDigestError),
    #[cfg(feature = "rollback")]
    #[error(transparent)]
    FixedDigest(nara_app::FixedDigestError),
    #[cfg(feature = "rollback")]
    #[error(transparent)]
    DesyncDetected(#[from] crate::rollback::DesyncReport),
    #[error("Postcard codec error: {0}")]
    Codec(#[from] postcard::Error),
    #[error(transparent)]
    Schema(#[from] nara_reflect::ComponentCodecError),
    #[error("invalid network data: {0}")]
    Malformed(&'static str),
    #[error("network values must be finite")]
    NonFinite,
    #[error("invalid network configuration: {0}")]
    InvalidConfig(&'static str),
    #[cfg(feature = "rollback")]
    #[error(transparent)]
    Input(#[from] nara_input::RecordedActionsError),
    #[cfg(feature = "rollback")]
    #[error("fixed simulation error: {0}")]
    Simulation(#[from] Box<nara_app::AppRunError>),
    #[cfg(feature = "rollback")]
    #[error(transparent)]
    Checkpoint(#[from] nara_app::FixedCheckpointError),
    #[cfg(feature = "rollback")]
    #[error(
        "register host fixed message {message} with App::add_rollback_message before queuing it in a rollback session"
    )]
    UnregisteredHostFixedMessage { message: &'static str },
    #[error("network timeline arithmetic overflow: {0}")]
    TimelineOverflow(&'static str),
    #[error("network input validation or quantization failed: {0}")]
    QuantizationInvalid(&'static str),
    #[error("network input payload ({encoded_bytes} B) exceeds usable MTU ({usable_mtu} B)")]
    MtuExceeded {
        encoded_bytes: usize,
        usable_mtu: usize,
    },
    #[error("portable checkpoint error: {0}")]
    PortableCheckpoint(String),
    #[error("rollback transaction aborted ({disposition}): {reason}")]
    RollbackAborted {
        disposition: &'static str,
        reason: String,
    },
    #[error("authoritative cut invalid: {0}")]
    AuthorityCutInvalid(String),
    #[error("host manifest handshake mismatch: {0}")]
    ManifestMismatch(String),
    #[error("chunked bulk transfer failed: {0}")]
    ChunkTransferFailed(String),
    #[error("network transport error: {0}")]
    Transport(String),
    #[error("networked physics host error: {0}")]
    PhysicsHost(String),
    #[error("settlement hook {hook} failed: {reason}")]
    SettlementFailed { hook: &'static str, reason: String },
    #[error("rollback coverage incomplete: {0}")]
    CoverageIncomplete(String),
}

#[cfg(feature = "rollback")]
impl From<nara_app::FixedDigestError> for NetError {
    fn from(error: nara_app::FixedDigestError) -> Self {
        match error {
            nara_app::FixedDigestError::NonFinite => Self::NonFinite,
            error => Self::FixedDigest(error),
        }
    }
}

#[cfg(feature = "rollback")]
fn rollback_resource_help(resource: &str) -> &'static str {
    match resource {
        "RagdollBodies3d" => {
            ". Disable Ragdoll3dPlugin in the rollback app and use animated rigs or deterministic rigid bodies through Physics3dPlugin"
        }
        "TiledNavMesh3d asynchronous baking" => {
            ". Configure TiledNavMesh3dPlugin::with_deterministic_bakes(true) before startup and set TiledNavMeshBakeSettings::deterministic to true if overriding the settings"
        }
        _ => "",
    }
}
