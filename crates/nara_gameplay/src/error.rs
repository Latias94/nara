use crate::{ActorKey, CatalogDigest, SimTick};

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum GameplayError {
    #[error("invalid gameplay state")]
    InvalidState,
    #[error("tag source {0:?} is managed by gameplay")]
    ReservedTagSource(crate::TagSource),
    #[error("gameplay arithmetic overflow")]
    Overflow,
    #[error("non-finite value")]
    NonFinite,
    #[error("invalid gameplay geometry")]
    InvalidGeometry,
    #[error("empty or inverted range")]
    InvalidRange,
    #[error("stale gameplay revision")]
    StaleRevision,
    #[error("expected simulation tick {expected:?}, received {actual:?}")]
    TickMismatch { expected: SimTick, actual: SimTick },
    #[error("unknown actor {0:?}")]
    UnknownActor(ActorKey),
    #[error("invalid {domain} identifier: {id}")]
    InvalidId { domain: &'static str, id: String },
    #[error("duplicate {domain}: {id}")]
    DuplicateId { domain: &'static str, id: String },
    #[error("unknown {domain}: {id}")]
    UnknownReference { domain: &'static str, id: String },
    #[error("{budget} limit {limit} exceeded by count {actual}")]
    LimitExceeded {
        budget: &'static str,
        limit: usize,
        actual: usize,
    },
    #[error("catalog digest mismatch: expected {expected:?}, received {actual:?}")]
    CatalogMismatch {
        expected: CatalogDigest,
        actual: CatalogDigest,
    },
    #[error("invalid {section} at byte {offset}: {reason}")]
    InvalidWire {
        section: &'static str,
        offset: usize,
        reason: &'static str,
    },
    #[error("unsupported {format} version {version}")]
    UnsupportedVersion { format: &'static str, version: u32 },
    #[error("invalid catalog at {path}: {reason}")]
    InvalidCatalog { path: String, reason: String },
    #[error("invalid input at edge {ordinal}: {reason}")]
    InvalidInput {
        ordinal: usize,
        reason: &'static str,
    },
    #[error("gameplay serialization failed: {0}")]
    Codec(String),
}
