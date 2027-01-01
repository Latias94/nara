//! Unified reload synchronization coordinator uniting file-watcher batches and explicit
//! `nara_sync` requests with 5-layer provenance (`Request -> Product -> Consumer -> Renderer -> Output`).

use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

use crate::{AssetHandleId, AssetProductRef, AssetSlotRevision, AssetStates, AssetVersion};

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
pub enum CatalogueFailure {
    RetryableIo {
        kind: std::io::ErrorKind,
        raw_os_error: Option<i32>,
        detail: String,
    },
    InvalidCatalogue {
        detail: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReloadSyncReceipt {
    /// Scan evidence belongs to the request even when no product was identified.
    pub catalogue_failure: Option<CatalogueFailure>,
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
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    requested_inputs: Option<BTreeSet<crate::source::ProjectInput>>,
    targets: BTreeMap<AssetId, SourceTargets>,
    published: Vec<PublishedProduct>,
}

struct PublishedProduct {
    reference: AssetProductRef,
    handle: AssetHandleId,
    slot: Option<AssetSlotRevision>,
    version: AssetVersion,
}

impl PublishedProduct {
    fn is_current(&self, world: &World) -> bool {
        world
            .get_resource::<crate::AssetServer>()
            .and_then(|server| server.product_handle_id(self.reference))
            == Some(self.handle)
            && world.get_resource::<AssetStates>().is_some_and(|states| {
                states.published_version_in(world, self.handle) == Some(self.version)
                    && states.published_slot_revision(self.handle).copied() == self.slot
            })
    }
}

#[derive(Default)]
pub(crate) struct SourceTargets {
    pub(crate) products: BTreeMap<AssetProductRef, AssetVersion>,
    pub(crate) consumers: BTreeSet<(u64, AssetProductRef)>,
}

impl ReloadConsumerProof {
    fn matches(&self, id: u64, reference: AssetProductRef) -> bool {
        self.consumer_id == id
            && self.product_ref.as_deref() == Some(reference.to_string().as_str())
    }
}

impl ActiveSyncRequest {
    fn finish_product(&mut self, reference: AssetProductRef, proof: ReloadProductProof) {
        let Some(target) = self.targets.get_mut(&proof.source_id) else {
            return;
        };
        target.products.remove(&reference);
        // A retained or failed product requires no new consumer decision.
        if proof.status != ReloadSyncStatus::Ok || proof.reason == Some(ReloadSyncReason::Unchanged)
        {
            target
                .consumers
                .retain(|&(_, product)| product != reference);
            if proof.reason == Some(ReloadSyncReason::Unchanged) {
                self.receipt
                    .consumers
                    .retain(|c| c.product_ref.as_ref() != Some(&proof.product_ref));
            }
        }
        self.receipt.products.push(proof);
    }

    fn progress(&mut self, presentation: ReloadPresentationState, world: Option<&World>) -> bool {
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
                || target.consumers.iter().any(|&(id, product)| {
                    !receipt
                        .consumers
                        .iter()
                        .any(|proof| proof.matches(id, product))
                })
        }) {
            return false;
        }
        let product_failure = receipt
            .products
            .iter()
            .any(|p| p.status != ReloadSyncStatus::Ok);
        let consumer_failure = receipt.consumers.iter().any(|c| !c.accepted);
        if product_failure || consumer_failure {
            // Select the reason from canonical proof order at completion.
            receipt.reason = None;
            let any_product = receipt
                .products
                .iter()
                .any(|p| p.status == ReloadSyncStatus::Ok);
            let any_consumer = receipt.consumers.iter().any(|c| c.accepted);
            receipt.status =
                if (product_failure && any_product) || (consumer_failure && any_consumer) {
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
        let applied_barrier = applied
            .output_frame_index
            .max(applied.submitted_frame_index)
            .max(self.baseline_output_frame);
        // Only watcher publications carry verified slots. A bare proof cannot certify a frame.
        if self.watched
            && (self.published.len() != receipt.products.len()
                || self
                    .published
                    .iter()
                    .any(|product| world.is_none_or(|world| !product.is_current(world))))
        {
            receipt.status = ReloadSyncStatus::Rejected;
            receipt.reason = Some(ReloadSyncReason::Superseded);
            return true;
        }
        if self.started_at.elapsed() < self.timeout
            && presentation.output_frame_index > applied_barrier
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

    fn finish(&mut self, mut receipt: ReloadSyncReceipt) -> &ReloadSyncReceipt {
        receipt.consumers.sort_unstable_by(|a, b| {
            (a.consumer_id, &a.product_ref).cmp(&(b.consumer_id, &b.product_ref))
        });
        receipt.products.sort_unstable_by(|a, b| {
            (&a.product_ref, a.source_id).cmp(&(&b.product_ref, b.source_id))
        });
        if receipt.reason.is_none()
            && matches!(
                receipt.status,
                ReloadSyncStatus::Partial | ReloadSyncStatus::Rejected
            )
        {
            receipt.reason = receipt
                .products
                .iter()
                .find(|p| p.status != ReloadSyncStatus::Ok)
                .and_then(|p| p.reason)
                .or_else(|| {
                    receipt
                        .consumers
                        .iter()
                        .find(|c| !c.accepted)
                        .and_then(|c| c.reason)
                })
                .or(Some(ReloadSyncReason::ConsumerRejected));
        }
        if self.receipts.len() == 64 {
            self.receipts.pop_front();
        }
        self.receipts.push_back(receipt);
        self.receipts.back().expect("just inserted receipt")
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
                catalogue_failure: None,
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
            #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
            requested_inputs: None,
            targets: Default::default(),
            published: Vec::new(),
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
                if let Some(reference) = active.targets.get(&proof.source_id).and_then(|target| {
                    target
                        .products
                        .keys()
                        .find(|reference| reference.to_string() == proof.product_ref)
                        .copied()
                }) {
                    active.finish_product(reference, proof);
                }
                return;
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
                || active.applied.is_some()
                || proof
                    .input_generation
                    .is_some_and(|generation| generation != active.receipt.input_generation)
                || (active.watched
                    && !active.targets.values().any(|t| {
                        t.consumers
                            .iter()
                            .any(|&(id, product)| proof.matches(id, product))
                    }))
            {
                return;
            }
            let consumers = &mut active.receipt.consumers;
            if let Some(existing) = consumers
                .iter_mut()
                .find(|c| c.consumer_id == proof.consumer_id && c.product_ref == proof.product_ref)
            {
                if existing.accepted {
                    *existing = proof;
                }
            } else {
                consumers.push(proof);
            }
        }
    }

    pub fn poll(
        &mut self,
        request_id: u64,
        presentation: ReloadPresentationState,
    ) -> ReloadSyncPoll {
        self.poll_with_world(request_id, presentation, None)
    }

    fn poll_with_world(
        &mut self,
        request_id: u64,
        presentation: ReloadPresentationState,
        world: Option<&World>,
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
                        catalogue_failure: None,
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
        } else if !active.progress(presentation, world) {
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
        ReloadSyncPoll::Complete(self.finish(receipt).clone())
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
    world.init_resource::<ReloadSyncCoordinator>();
    world.resource_scope(|world, mut sync: nara_ecs::Mut<ReloadSyncCoordinator>| {
        sync.poll_with_world(request_id, presentation, Some(world))
    })
}

pub fn is_sync_idle(world: &World) -> bool {
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    if !crate::watch::ProjectImportWatchPlugin::is_idle(world) {
        return false;
    }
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
    pub(crate) fn watch_inputs(&mut self, inputs: Option<BTreeSet<crate::source::ProjectInput>>) {
        if let Some(active) = &mut self.active {
            active.watched = true;
            active.observed = false;
            active.requested_inputs = inputs;
        }
    }

    pub(crate) fn requested_inputs(
        &self,
        generation: u64,
    ) -> Option<&Option<BTreeSet<crate::source::ProjectInput>>> {
        self.active
            .as_ref()
            .filter(|a| a.watched && !a.observed && a.receipt.input_generation == generation)
            .map(|a| &a.requested_inputs)
    }

    pub(crate) fn watch_targets(
        &mut self,
        targets: BTreeMap<AssetId, SourceTargets>,
        overrides: Vec<AssetProductRef>,
    ) {
        if let Some(active) = &mut self.active {
            for (id, new) in targets {
                let target = active.targets.entry(id).or_default();
                for (product, version) in new.products {
                    target.products.entry(product).or_insert(version);
                }
                target.consumers.extend(new.consumers);
            }
            active.observed = false;
            active.watched = true;
            for reference in overrides {
                if active
                    .receipt
                    .products
                    .iter()
                    .any(|proof| proof.product_ref == reference.to_string())
                {
                    continue;
                }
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

    pub(crate) fn retire_consumers(&mut self, subscribed: impl Fn(u64, AssetProductRef) -> bool) {
        let Some(active) = &mut self.active else {
            return;
        };
        if !active.observed || active.applied.is_some() {
            return;
        }
        let receipt = &mut active.receipt;
        for target in active.targets.values() {
            for &(consumer_id, product) in &target.consumers {
                if target.products.contains_key(&product)
                    || receipt
                        .consumers
                        .iter()
                        .any(|p| p.matches(consumer_id, product))
                    || subscribed(consumer_id, product)
                {
                    continue;
                }
                receipt.consumers.push(ReloadConsumerProof {
                    consumer_id,
                    kind: "scene".into(),
                    accepted: false,
                    reason: Some(ReloadSyncReason::ConsumerRejected),
                    detail: Some("Consumer retired or unsubscribed before publication".into()),
                    product_ref: Some(product.to_string()),
                    input_generation: Some(receipt.input_generation),
                });
            }
        }
    }

    pub(crate) fn reconcile_targets(
        &mut self,
        generation: u64,
        resident: impl Fn(AssetProductRef) -> bool,
    ) {
        let Some(active) = self
            .active
            .as_mut()
            .filter(|a| a.receipt.input_generation == generation)
        else {
            return;
        };
        let missing: Vec<_> = active
            .targets
            .values()
            .flat_map(|t| t.products.keys().copied())
            .filter(|&reference| !resident(reference))
            .collect();
        for reference in missing {
            active.finish_product(
                reference,
                ReloadProductProof {
                    source_id: reference.source_id(),
                    product_ref: reference.to_string(),
                    published_version: None,
                    status: ReloadSyncStatus::Rejected,
                    reason: Some(ReloadSyncReason::ConsumerRejected),
                    detail: Some("Product no longer resident at catalogue refresh".into()),
                },
            );
        }
    }

    pub(crate) fn fail_catalogue(&mut self, error: &crate::AssetScanError) {
        let detail = error.to_string();
        let (reason, failure) = match error {
            crate::AssetScanError::Io { source, .. } => (
                ReloadSyncReason::Deferred,
                CatalogueFailure::RetryableIo {
                    kind: source.kind(),
                    raw_os_error: source.raw_os_error(),
                    detail: detail.clone(),
                },
            ),
            _ => (
                ReloadSyncReason::ConsumerRejected,
                CatalogueFailure::InvalidCatalogue {
                    detail: detail.clone(),
                },
            ),
        };
        self.fail_watch(reason);
        if let Some(active) = &mut self.active {
            active.receipt.catalogue_failure = Some(failure);
            for target in active.targets.values() {
                for product in target.products.keys() {
                    active.receipt.products.push(ReloadProductProof {
                        source_id: product.source_id(),
                        product_ref: product.to_string(),
                        published_version: None,
                        status: ReloadSyncStatus::Rejected,
                        reason: Some(reason),
                        detail: Some(detail.clone()),
                    });
                }
            }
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
        use crate::{AssetServer, LoadState};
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
        let states = world.resource::<AssetStates>();
        let products = std::mem::take(&mut target.products);
        for (reference, previous) in products {
            let handle = world.resource::<AssetServer>().product_handle_id(reference);
            let state = handle.and_then(|handle| states.state(handle));
            let version = handle.and_then(|id| states.published_version_in(world, id));
            let detail = error
                .clone()
                .or_else(|| match state.map(|s| s.load_state()) {
                    Some(LoadState::Loaded) if version.is_some() => None,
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
                (ReloadSyncStatus::Ok, None)
            };
            if let (Some(handle), Some(version), None) = (handle, version, &detail) {
                active.published.push(PublishedProduct {
                    reference,
                    handle,
                    slot: states.published_slot_revision(handle).copied(),
                    version,
                });
            }
            active.finish_product(
                reference,
                ReloadProductProof {
                    source_id: id,
                    product_ref: reference.to_string(),
                    published_version: version.filter(|_| detail.is_none()).map(|v| v.raw()),
                    status,
                    reason,
                    detail,
                },
            );
        }
    }
}
