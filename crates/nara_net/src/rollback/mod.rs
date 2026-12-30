//! Fixed-tick prediction, in-memory checkpoints, and confirmed-state comparison.
//!
//! All peers use the same fixed step, seat assignment, and deterministic fixed systems.
//! Register a game's mutable simulation state before starting a session. Drive the host's
//! input collection and presentation separately from fixed simulation.

#[path = "digest.rs"]
mod canonical_fields;
mod digest {
    pub(super) use super::canonical_fields::{encode_value, entity_order};
    pub(super) use super::world::push_rotation;
}
pub mod forensics;
pub use forensics::{
    DesyncForensicsRecorder, DesyncForensicsReport, DigestLeaf, DivergenceStatus,
    ForensicSeatInput, ForensicsConfig, ForensicsEpoch, ForensicsRecord, SeatInputDiff,
    SubsystemDigestBreakdown, SubsystemLeafDiff, SubsystemRawKey,
};
pub mod pacing;
pub use pacing::{RollbackFrame, RollbackFrameBudget, RollbackFrameMetrics};
mod simulation;
mod topology;
mod transfer;
pub use crate::participant::SettledHostEffect as NaraEffect;
pub use simulation::{NaraSimulation, StagedEffects, StepObservation, StepTick};
pub use transfer::{NetworkBindings, PortableSetup};
#[cfg(any(feature = "nav-2d", feature = "nav-3d"))]
mod navigation;
#[cfg(any(feature = "physics-2d", feature = "physics-3d"))]
mod physics;
mod plan;
mod scope;

mod spatial;

mod world;
pub use plan::{RollbackAdmissionPolicy, RollbackPlan, RollbackPlanAudit};
pub use scope::{RollbackIdentity, RollbackLocal, RollbackTracked};

pub use world::{CanonicalDigest, NaraSnapshot, RollbackRng, RollbackWorldRunner};
#[cfg(test)]
pub(crate) mod contract_tests;
