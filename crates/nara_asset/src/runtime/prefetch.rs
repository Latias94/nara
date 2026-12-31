use crate::{
    AssetLease, AssetLoadError, AssetProductRef, AssetServer, RuntimeAssetRequest,
    SegmentCancellation,
};
use nara_ecs::World;
use std::{
    collections::BTreeMap,
    sync::{Mutex, PoisonError},
    task::{Context, Poll, Waker},
};

struct Job {
    order: super::io_scheduler::Order,
    future: RuntimeAssetRequest<'static>,
}

/// Frame-polled segment subscriptions and pins scoped to one mount and consumer.
/// Drop the group to cancel outstanding fetches and release its pins.
#[derive(Default)]
pub struct AssetPrefetches {
    generation: u64,
    cancel: Option<SegmentCancellation>,
    jobs: Mutex<BTreeMap<AssetProductRef, Job>>,
    failures: BTreeMap<AssetProductRef, AssetLoadError>,
    pins: BTreeMap<AssetProductRef, AssetLease>,
}

impl Drop for AssetPrefetches {
    fn drop(&mut self) {
        if let Some(cancel) = &self.cancel {
            cancel.cancel();
        }
    }
}

impl AssetPrefetches {
    pub(super) fn reset_if_remounted(&mut self, server: &AssetServer) -> bool {
        let generation = server.runtime_source_generation();
        if self.generation == generation {
            return false;
        }
        *self = Self::default();
        self.generation = generation;
        true
    }

    /// Polls at the asset update boundary on both native and Wasm. Dropping the future releases
    /// this request's subscription to the backend's shared fetch.
    pub fn advance(
        &mut self,
        world: &World,
        reference: AssetProductRef,
    ) -> Result<bool, AssetLoadError> {
        self.advance_with_priority(world, reference, super::IoPriority::Normal)
    }

    pub fn advance_with_priority(
        &mut self,
        world: &World,
        reference: AssetProductRef,
        priority: super::IoPriority,
    ) -> Result<bool, AssetLoadError> {
        let server = world.resource::<AssetServer>();
        self.reset_if_remounted(server);
        let jobs = self.jobs.get_mut().unwrap_or_else(PoisonError::into_inner);
        // A consumer may stop asking about a dependency as soon as it warms.
        // Reap the entire group before competing for its released capacity.
        jobs.retain(|&other, job| {
            if other == reference {
                return true;
            }
            match job.poll(server, other) {
                Ok(false) => true,
                Ok(true) => false,
                Err(error) => {
                    self.pins.remove(&other);
                    self.failures.insert(other, error);
                    false
                }
            }
        });
        if let Some(error) = self.failures.remove(&reference) {
            return Err(error);
        }
        let job = jobs.entry(reference).or_insert_with(|| {
            self.pins
                .entry(reference)
                .or_insert_with(|| server.acquire_lease(reference));
            let cancel = self.cancel.get_or_insert_default();
            let order = server.io.order(priority);
            Job {
                order,
                future: Box::pin(server.prefetch_prioritized(
                    reference,
                    cancel.clone(),
                    order,
                    true,
                )),
            }
        });
        server.io.promote(job.order, priority);
        let result = job.poll(server, reference);
        if !matches!(result, Ok(false)) {
            jobs.remove(&reference);
        }
        if result.is_err() {
            self.pins.remove(&reference);
        }
        result
    }
}

impl Job {
    fn poll(
        &mut self,
        server: &AssetServer,
        reference: AssetProductRef,
    ) -> Result<bool, AssetLoadError> {
        super::catch_asset_load(reference, || {
            if server
                .runtime_source()
                .is_some_and(|source| source.is_resident(reference, None))
            {
                return Ok(true);
            }
            match self
                .future
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
            {
                Poll::Ready(result) => result.map(|()| true),
                Poll::Pending => Ok(false),
            }
        })
    }
}
