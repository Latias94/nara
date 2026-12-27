//! Mutable, fallible, typed-slot rollback checkpoint, portable snapshot, and settlement contracts.
//!
//! These contracts decouple `nara_net` from concrete subsystem crates such as `nara_ai` while
//! supporting zero-copy CoW slot capture/recycling (for `BaryxHost2d`/`BaryxHost3d`), cross-App
//! portable checkpoints, atomic settlement coordination, and full `RollbackAbort` preservation.

use std::any::{Any, TypeId};

use nara_app::PluginId;
use nara_ecs::World;

use crate::{NetError, rollback::CanonicalDigest};

/// Type-erased typed-slot storage owned by Reelback's single `SnapshotRing`.
pub type ParticipantSlot = Option<Box<dyn Any + Send + Sync>>;

/// Mutable, fallible checkpoint participant supporting CoW capture and explicit slot recycling.
pub trait CheckpointParticipant: Send + Sync + 'static {
    /// Stable diagnostic and digest identifier (unique within a simulation host).
    fn id(&self) -> &'static str;

    /// Optional ECS resource covered by this participant for strict coverage admission.
    fn covers_resource(&self) -> Option<TypeId> {
        None
    }

    /// Optional plugin covered by this participant for strict coverage admission.
    fn covers_plugin(&self) -> Option<PluginId> {
        None
    }

    /// Captures live state into `slot`, reusing or recycling any previous allocation cleanly.
    fn capture_into(&self, world: &mut World, slot: &mut ParticipantSlot) -> Result<(), NetError>;

    /// Read-only validation executed BEFORE mutating any participant during rollback restore.
    fn preflight_restore(&self, world: &World, slot: &dyn Any) -> Result<(), NetError>;

    /// Restores live state from a previously validated slot.
    fn restore(&self, world: &mut World, slot: &dyn Any) -> Result<(), NetError>;

    /// Returns any pooled/CoW resources held in `slot` back to the owning subsystem before reuse.
    fn recycle(&self, world: &mut World, slot: &mut ParticipantSlot);

    /// Appends deterministic simulation state (excluding off-branch delivery queues) to `digest`.
    fn digest(&self, world: &World, digest: &mut CanonicalDigest) -> Result<(), NetError>;
}

/// Cross-world portable checkpoint participant (used for late join and candidate-world swap).
pub trait PortableParticipant: Send + Sync + 'static {
    /// Stable section identifier stored in the versioned Nara portable checkpoint envelope.
    fn section_id(&self) -> &'static str;

    /// Exports deterministic portable bytes for this participant.
    fn export(&self, world: &World) -> Result<Vec<u8>, NetError>;

    /// Imports portable bytes into a candidate world before atomic swap.
    fn import(&self, world: &mut World, bytes: &[u8]) -> Result<(), NetError>;
}

/// Authority domain controlling when irreversible host effects may settle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AuthorityDomain {
    /// Mode A peer-to-peer rollback: settles strictly from `session.frontier().committed`.
    ArenaCommitted,
    /// Mode B authoritative server: settles immediately at authoritative simulation ticks.
    AuthoritativeServer,
    /// Mode B client: settles only when all required scopes confirm a common frontier.
    AuthoritativeClientAllScopes,
    /// Mode C relay session owner: settles only while holding `epoch` outside topology barriers.
    RelayOwner { epoch: u64 },
}

/// Deterministic, stably ordered effect emitted by a [`SettlementHook`] once settled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettledHostEffect {
    pub source: &'static str,
    pub settled_nara_tick: u64,
    pub ordinal: u32,
    pub payload: Vec<u8>,
}

/// Decoupled settlement hook so subsystems like `nara_ai` can register atomic `settle_and_publish`
/// without creating a production `nara_net -> nara_ai` dependency.
pub trait SettlementHook: Send + Sync + 'static {
    /// Unique stable hook identifier used for deterministic merge ordering.
    fn id(&self) -> &'static str;

    /// Atomically settles effects up to `settled_nara_tick` (mapped from `CompletedTick(T) -> T+1`).
    /// On error, the subsystem MUST retain its previous watermark, publication, and pending queues.
    fn settle(
        &self,
        world: &mut World,
        settled_nara_tick: u64,
        restore_generation: u64,
        domain: AuthorityDomain,
    ) -> Result<Vec<SettledHostEffect>, NetError>;

    /// Reconciles off-branch delivery queues after a rollback restore even if the committed horizon
    /// did not advance.
    fn reconcile_after_restore(
        &self,
        _world: &mut World,
        _restore_generation: u64,
    ) -> Result<(), NetError> {
        Ok(())
    }
}

/// Unified rollback readiness report merging fixed hooks, runner participants, required capture &
/// digest coverage, taint state, and portable checkpoint admission.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RollbackCoverageAudit {
    pub world_tainted: bool,
    pub unknown_plugins: Vec<PluginId>,
    pub incompatible_plugins: Vec<(PluginId, &'static str)>,
    pub uncovered_checkpointable_plugins: Vec<PluginId>,
    pub missing_capture: Vec<&'static str>,
    pub missing_digest: Vec<&'static str>,
    pub missing_portable_participants: Vec<&'static str>,
}

impl RollbackCoverageAudit {
    /// True when same-world rollback is honestly covered and the world is untainted.
    #[must_use]
    pub fn is_same_world_ready(&self) -> bool {
        !self.world_tainted
            && self.unknown_plugins.is_empty()
            && self.incompatible_plugins.is_empty()
            && self.uncovered_checkpointable_plugins.is_empty()
            && self.missing_capture.is_empty()
            && self.missing_digest.is_empty()
    }

    /// True when both same-world rollback and cross-App portable checkpoints are ready.
    #[must_use]
    pub fn is_portable_ready(&self) -> bool {
        self.is_same_world_ready() && self.missing_portable_participants.is_empty()
    }
}

/// Preserved upstream rollback abort disposition (`CleanPreMutation` / `RescuedToPrePlan` /
/// `WorldMutated`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RollbackAbortDisposition {
    CleanPreMutation,
    RescuedToPrePlan,
    WorldMutated,
}

impl RollbackAbortDisposition {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CleanPreMutation => "clean_pre_mutation",
            Self::RescuedToPrePlan => "rescued_to_pre_plan",
            Self::WorldMutated => "world_mutated",
        }
    }

    /// True if simulation and presentation MUST stop and destroy/replace this world.
    #[must_use]
    pub const fn is_poisoned(self) -> bool {
        matches!(self, Self::WorldMutated)
    }
}

/// Full diagnostic record preserved when a Reelback rollback transaction aborts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RollbackAbortReport {
    pub disposition: RollbackAbortDisposition,
    pub reconciled_before_abort: bool,
    pub rescue_failure: Option<String>,
    pub reason: String,
}

impl RollbackAbortReport {
    #[must_use]
    pub const fn is_poisoned(&self) -> bool {
        self.disposition.is_poisoned()
    }

    #[must_use]
    pub fn into_error(self) -> NetError {
        NetError::RollbackAborted {
            disposition: self.disposition.as_str(),
            reason: match self.rescue_failure {
                Some(rescue) => format!("{} (rescue failed: {rescue})", self.reason),
                None => self.reason,
            },
        }
    }
}
