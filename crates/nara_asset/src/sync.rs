//! Unified reload synchronization coordinator uniting file-watcher batches and explicit
//! `nara_sync` requests with 5-layer provenance (`Request -> Product -> Consumer -> Renderer -> Output`).

use std::time::{Duration, Instant};

use nara_core::AssetId;
use nara_ecs::{Resource, World};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ReloadSyncStage {
    Observed,
    Applied,
    Presented,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReloadSyncStatus {
    Ok,
    Partial,
    Rejected,
    TimedOut,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReloadSyncReason {
    UnsupportedMode,
    Unchanged,
    SnapshotOverride,
    Superseded,
    Deferred,
    ConsumerRejected,
    RendererFallback,
    DeviceLost,
    Timeout,
    MissingWatcher,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReloadProductProof {
    pub source_id: AssetId,
    pub product_ref: String,
    pub published_version: Option<u64>,
    pub status: ReloadSyncStatus,
    pub reason: Option<ReloadSyncReason>,
    pub detail: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReloadConsumerProof {
    pub consumer_id: u64,
    pub kind: String,
    pub accepted: bool,
    pub reason: Option<ReloadSyncReason>,
    pub detail: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReloadSyncReceipt {
    pub request_id: u64,
    pub target_stage: ReloadSyncStage,
    pub reached_stage: Option<ReloadSyncStage>,
    pub status: ReloadSyncStatus,
    pub reason: Option<ReloadSyncReason>,
    pub input_generation: u64,
    pub products: Vec<ReloadProductProof>,
    pub consumers: Vec<ReloadConsumerProof>,
    pub renderer_generation: Option<u64>,
    pub output_frame_index: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReloadPresentationState {
    pub output_applicable: bool,
    pub renderer_generation: Option<u64>,
    pub renderer_fallback: bool,
    pub device_lost: bool,
    pub output_frame_index: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReloadSyncPoll {
    Pending { needs_present: bool },
    Complete(ReloadSyncReceipt),
}

#[derive(Default, Resource)]
pub struct ReloadSyncCoordinator {
    next_request_id: u64,
    input_generation: u64,
    active: Option<ActiveSyncRequest>,
    last_receipt: Option<ReloadSyncReceipt>,
}

struct ActiveSyncRequest {
    request_id: u64,
    target_stage: ReloadSyncStage,
    started_at: Instant,
    timeout: Duration,
    explicit_paths: Vec<String>,
    baseline_output_frame: Option<u64>,
    products: Vec<ReloadProductProof>,
    consumers: Vec<ReloadConsumerProof>,
}

impl ReloadSyncCoordinator {
    pub fn input_generation(&self) -> u64 {
        self.input_generation
    }

    pub fn last_receipt(&self) -> Option<&ReloadSyncReceipt> {
        self.last_receipt.as_ref()
    }

    pub fn is_idle(&self) -> bool {
        self.active.is_none()
    }

    pub fn begin_request(
        &mut self,
        target_stage: ReloadSyncStage,
        explicit_paths: Vec<String>,
        timeout: Duration,
        baseline_output_frame: Option<u64>,
    ) -> u64 {
        self.next_request_id = self.next_request_id.saturating_add(1).max(1);
        let request_id = self.next_request_id;
        self.active = Some(ActiveSyncRequest {
            request_id,
            target_stage,
            started_at: Instant::now(),
            timeout,
            explicit_paths,
            baseline_output_frame,
            products: Vec::new(),
            consumers: Vec::new(),
        });
        request_id
    }

    pub fn note_input_generation(&mut self, generation: u64) {
        self.input_generation = self.input_generation.max(generation);
    }

    pub fn record_product_proof(&mut self, proof: ReloadProductProof) {
        if let Some(active) = &mut self.active {
            active.products.push(proof);
        }
    }

    pub fn record_consumer_proof(&mut self, proof: ReloadConsumerProof) {
        if let Some(active) = &mut self.active {
            active.consumers.push(proof);
        }
    }

    pub fn poll(
        &mut self,
        request_id: u64,
        presentation: ReloadPresentationState,
    ) -> ReloadSyncPoll {
        let Some(active) = self.active.as_ref() else {
            return ReloadSyncPoll::Complete(ReloadSyncReceipt {
                request_id,
                target_stage: ReloadSyncStage::Observed,
                reached_stage: None,
                status: ReloadSyncStatus::Rejected,
                reason: Some(ReloadSyncReason::Superseded),
                input_generation: self.input_generation,
                products: Vec::new(),
                consumers: Vec::new(),
                renderer_generation: presentation.renderer_generation,
                output_frame_index: presentation.output_frame_index,
            });
        };
        if active.request_id != request_id {
            return ReloadSyncPoll::Complete(ReloadSyncReceipt {
                request_id,
                target_stage: active.target_stage,
                reached_stage: None,
                status: ReloadSyncStatus::Rejected,
                reason: Some(ReloadSyncReason::Superseded),
                input_generation: self.input_generation,
                products: Vec::new(),
                consumers: Vec::new(),
                renderer_generation: presentation.renderer_generation,
                output_frame_index: presentation.output_frame_index,
            });
        }
        if active.target_stage == ReloadSyncStage::Presented && !presentation.output_applicable {
            let active = self.active.take().expect("active request checked");
            let receipt = ReloadSyncReceipt {
                request_id: active.request_id,
                target_stage: active.target_stage,
                reached_stage: None,
                status: ReloadSyncStatus::Rejected,
                reason: Some(ReloadSyncReason::UnsupportedMode),
                input_generation: self.input_generation,
                products: active.products,
                consumers: active.consumers,
                renderer_generation: presentation.renderer_generation,
                output_frame_index: presentation.output_frame_index,
            };
            self.last_receipt = Some(receipt.clone());
            return ReloadSyncPoll::Complete(receipt);
        }
        if presentation.device_lost {
            let active = self.active.take().expect("active request checked");
            let receipt = ReloadSyncReceipt {
                request_id: active.request_id,
                target_stage: active.target_stage,
                reached_stage: Some(ReloadSyncStage::Applied),
                status: ReloadSyncStatus::Rejected,
                reason: Some(ReloadSyncReason::DeviceLost),
                input_generation: self.input_generation,
                products: active.products,
                consumers: active.consumers,
                renderer_generation: presentation.renderer_generation,
                output_frame_index: presentation.output_frame_index,
            };
            self.last_receipt = Some(receipt.clone());
            return ReloadSyncPoll::Complete(receipt);
        }
        if active.started_at.elapsed() >= active.timeout && !active.timeout.is_zero() {
            let active = self.active.take().expect("active request checked");
            let receipt = ReloadSyncReceipt {
                request_id: active.request_id,
                target_stage: active.target_stage,
                reached_stage: None,
                status: ReloadSyncStatus::TimedOut,
                reason: Some(ReloadSyncReason::Timeout),
                input_generation: self.input_generation,
                products: active.products,
                consumers: active.consumers,
                renderer_generation: presentation.renderer_generation,
                output_frame_index: presentation.output_frame_index,
            };
            self.last_receipt = Some(receipt.clone());
            return ReloadSyncPoll::Complete(receipt);
        }
        let _ = (&active.explicit_paths, active.baseline_output_frame);
        let active = self.active.take().expect("active request checked");
        let receipt = ReloadSyncReceipt {
            request_id: active.request_id,
            target_stage: active.target_stage,
            reached_stage: Some(active.target_stage),
            status: ReloadSyncStatus::Ok,
            reason: Some(ReloadSyncReason::Unchanged),
            input_generation: self.input_generation,
            products: active.products,
            consumers: active.consumers,
            renderer_generation: presentation.renderer_generation,
            output_frame_index: presentation.output_frame_index,
        };
        self.last_receipt = Some(receipt.clone());
        ReloadSyncPoll::Complete(receipt)
    }
}

pub fn begin_sync(
    world: &mut World,
    target_stage: ReloadSyncStage,
    explicit_paths: Vec<String>,
    timeout: Duration,
    baseline_output_frame: Option<u64>,
) -> u64 {
    world
        .get_resource_or_insert_with(ReloadSyncCoordinator::default)
        .begin_request(target_stage, explicit_paths, timeout, baseline_output_frame)
}

pub fn poll_sync(
    world: &mut World,
    request_id: u64,
    presentation: ReloadPresentationState,
) -> ReloadSyncPoll {
    world
        .get_resource_or_insert_with(ReloadSyncCoordinator::default)
        .poll(request_id, presentation)
}

pub fn is_sync_idle(world: &World) -> bool {
    world
        .get_resource::<ReloadSyncCoordinator>()
        .is_none_or(ReloadSyncCoordinator::is_idle)
}

pub fn record_consumer_outcome(world: &mut World, proof: ReloadConsumerProof) {
    if let Some(mut coordinator) = world.get_resource_mut::<ReloadSyncCoordinator>() {
        coordinator.record_consumer_proof(proof);
    }
}

pub fn record_product_outcome(world: &mut World, proof: ReloadProductProof) {
    if let Some(mut coordinator) = world.get_resource_mut::<ReloadSyncCoordinator>() {
        coordinator.record_product_proof(proof);
    }
}

pub fn note_input_generation(world: &mut World, generation: u64) {
    if let Some(mut coordinator) = world.get_resource_mut::<ReloadSyncCoordinator>() {
        coordinator.note_input_generation(generation);
    }
}
