//! Bounded, text-free correlations for projected input and action contributions.
use crate::{ActionPhase, InputDeviceKind, InputSeatId, InputWindowId, ModalPolicy};
use nara_core::diagnostics::BoundedHistory;
use nara_ecs::Resource;
use std::{collections::VecDeque, sync::OnceLock};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BindingRevision(pub u64);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct InputCorrelationId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptFamily {
    KeyboardMouse,
    Xbox,
    PlayStation,
    Nintendo,
    GenericGamepad,
    Touch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmConvention {
    SouthConfirm,
    EastConfirm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputTraceStage {
    Physical,
    Calibrated,
    BindingMatched,
    ContextSelected,
    Consumed,
    Triggered,
    FixedPublished,
    Buffered,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HapticCapability {
    Unknown,
    Unsupported,
    Available,
    TemporarilyUnavailable,
    PermissionDenied,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputConsumptionOwner {
    Unclaimed,
    Capture,
    Ui,
    VirtualControls,
    WorldUi,
    Gameplay,
    System,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputDispositionReason {
    Pending,
    Consumed,
    Delivered,
    Unbound,
    Blocked,
    Cancelled,
    Rejected,
    Expired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputDisposition {
    pub owner: InputConsumptionOwner,
    pub reason: InputDispositionReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputDispositionRecord {
    pub correlation: InputCorrelationId,
    pub edge_id: u64,
    pub contribution_id: Option<u64>,
    pub owner: InputConsumptionOwner,
    pub reason: InputDispositionReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputTraceReason {
    Matched,
    Unbound,
    DeadZone,
    ModalConsumed,
    Blocked,
    Consumed,
    Triggered,
    Published,
    Buffered,
    Expired,
    Cancelled,
    DeviceLost,
    StaleBinding,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputContextSummary {
    pub context_id: u64,
    pub priority: i32,
    pub policy: ModalPolicy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputLastActionSummary {
    pub event_id: u64,
    pub action_id: u64,
    pub phase: ActionPhase,
    pub consumed_by: InputConsumptionOwner,
    pub scope_id: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputHapticsSummary {
    pub capability: HapticCapability,
    pub supported: bool,
    pub active: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InputBufferSummary {
    pub pending: u32,
    pub expired: u64,
    pub discarded: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InputCaptureSummary {
    pub pointer: bool,
    pub touches: u32,
    pub remapping: bool,
}

/// Physical event origin, independent of the seat's keyboard/gamepad prompt preference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputEventDevice {
    KeyboardMouse,
    Gamepad(u64),
    Touch,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct InputWhyDecision {
    pub source_device: InputEventDevice,
    pub event_id: u64,
    /// Keyboard/gamepad prompt device. Use source_device for physical attribution.
    pub device: InputDeviceKind,
    pub control: u32,
    pub raw_value: Option<f32>,
    pub calibrated_value: Option<f32>,
    pub binding_id: Option<u64>,
    pub winning_context_id: Option<u64>,
    pub consumed_by: InputConsumptionOwner,
    pub trigger_phase: Option<ActionPhase>,
    pub fixed_tick: Option<u64>,
    pub fixed_action_emitted: bool,
    pub stage: InputTraceStage,
    pub reason: InputTraceReason,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct InputCausalSnapshot {
    pub available: bool,
    pub window: InputWindowId,
    pub seat: InputSeatId,
    pub active_device: InputDeviceKind,
    pub layout: Option<PromptFamily>,
    pub confirm: Option<ConfirmConvention>,
    pub binding_revision: BindingRevision,
    pub contexts: Vec<InputContextSummary>,
    pub last_action: Option<InputLastActionSummary>,
    pub buffers: InputBufferSummary,
    pub capture: InputCaptureSummary,
    pub haptics: Option<InputHapticsSummary>,
}

impl InputCausalSnapshot {
    pub fn unavailable() -> Self {
        Self::default()
    }
}

/// Event IDs are monotonic producer IDs, independent of frame-local edge indices.
#[derive(Resource, Default)]
pub struct InputCausalState {
    pub(crate) snapshot: InputCausalSnapshot,
    pub(crate) decisions: VecDeque<InputWhyDecision>,
}

impl InputCausalState {
    /// Publish capture for the endpoint of the most recent input decision.
    pub fn update_pointer_capture(
        &mut self,
        captured: impl FnOnce(InputWindowId, InputSeatId) -> bool,
    ) {
        self.snapshot.capture.pointer = captured(self.snapshot.window, self.snapshot.seat);
    }

    pub fn snapshot(&self) -> InputCausalSnapshot {
        self.snapshot.clone()
    }

    pub fn why(&self, event_id: u64) -> Option<InputWhyDecision> {
        self.decisions
            .iter()
            .rev()
            .find(|d| d.event_id == event_id)
            .copied()
    }
}

struct LedgerEntry {
    record: InputDispositionRecord,
    finalized: OnceLock<InputDisposition>,
}

/// Admission allocates a session-local ID. Routing appends one record per projected
/// edge/contribution before cleanup. Applied receipts read the final disposition.
#[derive(Resource)]
pub struct InputCorrelationLedger {
    next: u64,
    records: BoundedHistory<LedgerEntry>,
}

impl Default for InputCorrelationLedger {
    fn default() -> Self {
        Self {
            next: 0,
            records: BoundedHistory::new(Self::CAPACITY),
        }
    }
}
impl InputCorrelationLedger {
    pub const CAPACITY: usize = 2048;
    pub fn allocate(&mut self) -> Option<InputCorrelationId> {
        self.next = self.next.checked_add(1)?;
        Some(InputCorrelationId(self.next))
    }

    pub fn record(&mut self, record: InputDispositionRecord) {
        self.records.push(LedgerEntry {
            record,
            finalized: OnceLock::new(),
        });
    }

    pub fn records(
        &self,
        id: InputCorrelationId,
    ) -> impl DoubleEndedIterator<Item = &InputDispositionRecord> {
        self.records
            .iter()
            .map(|entry| &entry.record)
            .filter(move |r| r.correlation == id)
    }

    pub fn finalize(&mut self, id: InputCorrelationId, disposition: InputDisposition) -> bool {
        let Some(last) = self
            .records
            .iter()
            .rev()
            .find(|r| r.record.correlation == id)
        else {
            return false;
        };
        *last.finalized.get_or_init(|| disposition) == disposition
    }

    pub fn disposition(&self, id: InputCorrelationId) -> Option<InputDisposition> {
        self.records
            .iter()
            .rev()
            .find(|r| r.record.correlation == id)?
            .finalized
            .get()
            .copied()
    }

    pub fn overwritten(&self) -> u64 {
        self.records.overwritten()
    }
}

#[test]
fn correlation_survives_multiple_contributions_until_evicted() {
    let mut ledger = InputCorrelationLedger::default();
    let id = ledger.allocate().unwrap();
    let record = InputDispositionRecord {
        correlation: id,
        edge_id: 1,
        contribution_id: None,
        owner: InputConsumptionOwner::Unclaimed,
        reason: InputDispositionReason::Pending,
    };
    ledger.record(record);
    ledger.record(InputDispositionRecord {
        edge_id: 2,
        contribution_id: Some(3),
        ..record
    });
    let result = InputDisposition {
        owner: InputConsumptionOwner::Ui,
        reason: InputDispositionReason::Consumed,
    };
    assert_eq!(ledger.disposition(id), None);
    assert!(ledger.finalize(id, result));
    assert_eq!(
        ledger.records(id).next_back().unwrap().reason,
        InputDispositionReason::Pending
    );
    assert_eq!(ledger.records(id).count(), 2);
    assert_eq!(ledger.disposition(id), Some(result));
    let other = ledger.allocate().unwrap();
    for _ in 0..InputCorrelationLedger::CAPACITY {
        ledger.record(InputDispositionRecord {
            correlation: other,
            ..record
        });
    }
    assert_eq!(ledger.overwritten(), 2);
    assert_eq!(ledger.disposition(id), None);
}
