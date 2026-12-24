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
    pub product_ref: Option<String>,
    pub input_generation: Option<u64>,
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
    pub submitted_frame_index: Option<u64>,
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
    receipts: std::collections::VecDeque<ReloadSyncReceipt>,
}

struct ActiveSyncRequest {
    receipt: ReloadSyncReceipt,
    started_at: Instant,
    timeout: Duration,
    baseline_output_frame: Option<u64>,
    applied: Option<ReloadPresentationState>,
    observed: bool,
    watched: bool,
    targets: std::collections::BTreeMap<AssetId, SourceTargets>,
}

#[derive(Default)]
pub(crate) struct SourceTargets {
    pub(crate) products: Vec<(crate::AssetProductRef, u64)>,
    pub(crate) consumers: std::collections::BTreeSet<u64>,
    needs_consumers: bool,
}

impl ActiveSyncRequest {
    fn progress(&mut self, presentation: ReloadPresentationState) -> bool {
        use ReloadSyncStage::*;
        let receipt = &mut self.receipt;
        if !self.observed {
            return false;
        }
        receipt.reached_stage = Some(Observed);
        if receipt.target_stage == Observed {
            if self.targets.is_empty() && receipt.products.is_empty() {
                receipt.reason = Some(ReloadSyncReason::Unchanged);
            }
            return true;
        }
        if self.targets.values().any(|target| {
            !target.products.is_empty()
                || target.needs_consumers
                    && target.consumers.iter().any(|id| {
                        !receipt
                            .consumers
                            .iter()
                            .any(|proof| proof.consumer_id == *id)
                    })
        }) {
            return false;
        }
        let product_failure = receipt
            .products
            .iter()
            .find(|p| p.status != ReloadSyncStatus::Ok);
        let consumer_failure = receipt.consumers.iter().find(|c| !c.accepted);
        let any_product = receipt
            .products
            .iter()
            .any(|p| p.status == ReloadSyncStatus::Ok);
        let any_consumer = receipt.consumers.iter().any(|c| c.accepted);
        if product_failure.is_some() || consumer_failure.is_some() {
            receipt.reason = product_failure
                .and_then(|p| p.reason)
                .or_else(|| consumer_failure.and_then(|c| c.reason))
                .or(Some(ReloadSyncReason::ConsumerRejected));
            receipt.status = if (product_failure.is_some() && any_product)
                || (consumer_failure.is_some() && any_consumer)
            {
                ReloadSyncStatus::Partial
            } else {
                ReloadSyncStatus::Rejected
            };
            return true;
        }
        if receipt
            .products
            .iter()
            .all(|p| p.reason == Some(ReloadSyncReason::Unchanged))
            && receipt.consumers.is_empty()
        {
            receipt.reason = Some(ReloadSyncReason::Unchanged);
        }
        receipt.reached_stage = Some(Applied);
        if receipt.target_stage == Applied {
            return true;
        }
        let applied = self.applied.get_or_insert(presentation);
        if self.started_at.elapsed() < self.timeout
            && presentation.output_frame_index
                > applied.output_frame_index.max(self.baseline_output_frame)
            && presentation.renderer_generation.is_some()
            && presentation.renderer_generation >= applied.renderer_generation
        {
            receipt.reached_stage = Some(Presented);
            return true;
        }
        false
    }
}

impl ReloadSyncCoordinator {
    pub fn input_generation(&self) -> u64 {
        self.input_generation
    }
    pub fn last_receipt(&self) -> Option<&ReloadSyncReceipt> {
        self.receipts.back()
    }
    pub fn is_idle(&self) -> bool {
        self.active.is_none()
    }

    fn finish(&mut self, receipt: ReloadSyncReceipt) {
        if self.receipts.len() == 64 {
            self.receipts.pop_front();
        }
        self.receipts.push_back(receipt);
    }

    /// Starts a request for an already observed batch. Use [`begin_sync`] to force
    /// paths through the project watcher and bind its target products and consumers.
    pub fn begin_request(
        &mut self,
        target_stage: ReloadSyncStage,
        _explicit_paths: Vec<String>,
        timeout: Duration,
        baseline_output_frame: Option<u64>,
    ) -> u64 {
        self.note_input_generation(self.input_generation.saturating_add(1));
        self.next_request_id += 1;
        let request_id = self.next_request_id;
        self.active = Some(ActiveSyncRequest {
            receipt: ReloadSyncReceipt {
                request_id,
                target_stage,
                reached_stage: None,
                status: ReloadSyncStatus::Ok,
                reason: None,
                input_generation: self.input_generation,
                products: Vec::new(),
                consumers: Vec::new(),
                renderer_generation: None,
                output_frame_index: None,
            },
            started_at: Instant::now(),
            timeout,
            baseline_output_frame,
            applied: None,
            observed: true,
            watched: false,
            targets: Default::default(),
        });
        request_id
    }

    pub fn note_input_generation(&mut self, generation: u64) {
        if generation <= self.input_generation {
            return;
        }
        self.input_generation = generation;
        if let Some(mut active) = self.active.take() {
            active.receipt.status = ReloadSyncStatus::Rejected;
            active.receipt.reason = Some(ReloadSyncReason::Superseded);
            self.finish(active.receipt);
        }
    }

    pub fn record_product_proof(&mut self, proof: ReloadProductProof) {
        if let Some(active) = &mut self.active {
            if active.watched {
                let Some(target) = active.targets.get_mut(&proof.source_id) else {
                    return;
                };
                let Some(index) = target
                    .products
                    .iter()
                    .position(|(reference, _)| reference.to_string() == proof.product_ref)
                else {
                    return;
                };
                target.products.swap_remove(index);
                target.needs_consumers |= proof.status == ReloadSyncStatus::Ok
                    && proof.reason != Some(ReloadSyncReason::Unchanged);
            }
            let products = &mut active.receipt.products;
            products
                .retain(|p| p.product_ref != proof.product_ref || p.source_id != proof.source_id);
            products.push(proof);
        }
    }

    pub fn record_consumer_proof(&mut self, proof: ReloadConsumerProof) {
        if let Some(active) = &mut self.active {
            if !active.observed
                || (active.watched
                    && !active
                        .targets
                        .values()
                        .any(|t| t.consumers.contains(&proof.consumer_id)))
            {
                return;
            }
            let consumers = &mut active.receipt.consumers;
            consumers.retain(|c| c.consumer_id != proof.consumer_id);
            consumers.push(proof);
        }
    }

    pub fn poll(
        &mut self,
        request_id: u64,
        presentation: ReloadPresentationState,
    ) -> ReloadSyncPoll {
        use ReloadSyncReason::*;
        let Some(mut active) = self
            .active
            .take_if(|request| request.receipt.request_id == request_id)
        else {
            return ReloadSyncPoll::Complete(
                self.receipts
                    .iter()
                    .find(|receipt| receipt.request_id == request_id)
                    .cloned()
                    .unwrap_or(ReloadSyncReceipt {
                        request_id,
                        target_stage: ReloadSyncStage::Observed,
                        reached_stage: None,
                        status: ReloadSyncStatus::Rejected,
                        reason: Some(Superseded),
                        input_generation: self.input_generation,
                        products: Vec::new(),
                        consumers: Vec::new(),
                        renderer_generation: None,
                        output_frame_index: None,
                    }),
            );
        };
        let failure = if active.receipt.target_stage == ReloadSyncStage::Presented
            && !presentation.output_applicable
        {
            Some(UnsupportedMode)
        } else if active.receipt.status == ReloadSyncStatus::Rejected {
            active.receipt.reason
        } else if active.receipt.target_stage != ReloadSyncStage::Presented {
            None
        } else if presentation.device_lost {
            Some(DeviceLost)
        } else if presentation.renderer_fallback {
            Some(RendererFallback)
        } else {
            None
        };
        if let Some(reason) = failure {
            active.receipt.status = ReloadSyncStatus::Rejected;
            active.receipt.reason = Some(reason);
        } else if !active.progress(presentation) {
            if active.started_at.elapsed() < active.timeout {
                let needs_present = active.applied.is_some();
                self.active = Some(active);
                return ReloadSyncPoll::Pending { needs_present };
            }
            active.receipt.status = ReloadSyncStatus::TimedOut;
            active.receipt.reason = Some(Timeout);
        }
        let mut receipt = active.receipt;
        receipt.renderer_generation = presentation.renderer_generation;
        receipt.output_frame_index = presentation.output_frame_index;
        receipt.consumers.sort_by_key(|proof| proof.consumer_id);
        receipt
            .products
            .sort_by(|a, b| a.product_ref.cmp(&b.product_ref));
        self.finish(receipt.clone());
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
    let id = world
        .get_resource_or_insert_with(ReloadSyncCoordinator::default)
        .begin_request(target_stage, Vec::new(), timeout, baseline_output_frame);
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    if crate::watch::ProjectImportWatchPlugin::force_sync(world, explicit_paths) {
        return id;
    }
    #[cfg(not(all(feature = "authoring", feature = "hot-reload", any(unix, windows))))]
    let _ = explicit_paths;
    if let Some(active) = &mut world.resource_mut::<ReloadSyncCoordinator>().active {
        active.receipt.status = ReloadSyncStatus::Rejected;
        active.receipt.reason = Some(ReloadSyncReason::MissingWatcher);
    }
    id
}

pub fn poll_sync(
    world: &mut World,
    request_id: u64,
    presentation: ReloadPresentationState,
) -> ReloadSyncPoll {
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    if world
        .get_resource::<ReloadSyncCoordinator>()
        .and_then(|sync| sync.active.as_ref())
        .is_some_and(|active| active.watched && active.receipt.request_id == request_id)
    {
        crate::watch::ProjectImportWatchPlugin::check_sync(world);
    }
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

#[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
impl ReloadSyncCoordinator {
    pub(crate) fn watch_targets(
        &mut self,
        targets: std::collections::BTreeMap<AssetId, SourceTargets>,
        overrides: Vec<crate::AssetProductRef>,
    ) {
        if let Some(active) = &mut self.active {
            active.targets = targets;
            active.observed = false;
            active.watched = true;
            for reference in overrides {
                active.receipt.products.push(ReloadProductProof {
                    source_id: reference.source_id(),
                    product_ref: reference.to_string(),
                    published_version: None,
                    status: ReloadSyncStatus::Rejected,
                    reason: Some(ReloadSyncReason::SnapshotOverride),
                    detail: None,
                });
            }
        }
    }

    pub(crate) fn observed(&mut self) {
        if let Some(active) = &mut self.active
            && !active.observed
        {
            active.observed = true;
            active.receipt.reached_stage = Some(ReloadSyncStage::Observed);
        }
    }

    pub(crate) fn retire_consumers(&mut self, consumers: &[crate::ProjectReloadConsumer]) {
        let Some(active) = &mut self.active else {
            return;
        };
        if !active.observed || active.applied.is_some() {
            return;
        }
        let missing: std::collections::BTreeSet<_> = active
            .targets
            .values()
            .flat_map(|t| t.consumers.iter().copied())
            .filter(|id| {
                !consumers.iter().any(|c| c.id == *id)
                    && !active
                        .receipt
                        .consumers
                        .iter()
                        .any(|p| p.consumer_id == *id)
            })
            .collect();
        let generation = active.receipt.input_generation;
        for consumer_id in missing {
            self.record_consumer_proof(ReloadConsumerProof {
                consumer_id,
                kind: "scene".into(),
                accepted: false,
                reason: Some(ReloadSyncReason::ConsumerRejected),
                detail: Some("Consumer retired before publication".into()),
                product_ref: None,
                input_generation: Some(generation),
            });
        }
    }

    pub(crate) fn fail_watch(&mut self, reason: ReloadSyncReason) {
        if let Some(active) = &mut self.active {
            active.receipt.status = ReloadSyncStatus::Rejected;
            active.receipt.reason = Some(reason);
        }
    }

    pub(crate) fn finish_source(
        &mut self,
        world: &World,
        generation: u64,
        id: AssetId,
        error: Option<String>,
    ) {
        use crate::{AssetServer, AssetStates, LoadState};
        let Some(active) = self
            .active
            .as_mut()
            .filter(|a| a.receipt.input_generation == generation)
        else {
            return;
        };
        let Some(target) = active.targets.get_mut(&id) else {
            return;
        };
        let mut changed = false;
        for (reference, previous) in target.products.drain(..) {
            let state = world
                .resource::<AssetServer>()
                .product_handle_id(reference)
                .and_then(|handle| world.resource::<AssetStates>().state(handle));
            let version = state.and_then(|s| s.usable_version()).map(|v| v.raw());
            let detail = error
                .clone()
                .or_else(|| match state.map(|s| s.load_state()) {
                    Some(LoadState::Loaded) => None,
                    Some(LoadState::Failed { message }) => Some(message.clone()),
                    _ => Some("Product no longer resident".into()),
                });
            let (status, reason) = if detail.is_some() {
                (
                    ReloadSyncStatus::Rejected,
                    Some(ReloadSyncReason::ConsumerRejected),
                )
            } else if version == Some(previous) {
                (ReloadSyncStatus::Ok, Some(ReloadSyncReason::Unchanged))
            } else {
                changed = true;
                (ReloadSyncStatus::Ok, None)
            };
            active.receipt.products.push(ReloadProductProof {
                source_id: id,
                product_ref: reference.to_string(),
                published_version: version.filter(|_| detail.is_none()),
                status,
                reason,
                detail,
            });
        }
        // Keep the frozen IDs for failure events in the scene update. Only a
        // published change requires a decision from every consumer.
        target.needs_consumers |= changed;
    }
}
