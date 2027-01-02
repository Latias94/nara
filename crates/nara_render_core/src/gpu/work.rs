use std::{
    collections::{BTreeMap, HashSet},
    num::NonZeroU64,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    },
};

use std::sync::atomic::AtomicUsize;

use super::WgpuRenderError;
use crate::RenderTarget;

mod ingress;
mod profiling;
mod retirement;

#[cfg(any(test, target_family = "wasm"))]
pub use ingress::ValidationRedraw;
pub(super) use ingress::{CallbackIngress, GpuEvent};
pub use profiling::*;
#[cfg(any(test, all(target_arch = "wasm32", not(feature = "wasm-retire"))))]
use retirement::browser_retirement;
#[cfg(not(target_arch = "wasm32"))]
pub use retirement::retire_on_worker;
#[cfg(target_arch = "wasm32")]
pub(super) use retirement::retire_on_worker;
#[cfg(any(target_os = "windows", target_os = "linux"))]
pub use retirement::retire_on_worker_with;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GpuEpoch(NonZeroU64);

impl GpuEpoch {
    pub(super) fn next() -> Result<Self, WgpuRenderError> {
        static LATEST: AtomicU64 = AtomicU64::new(0);
        LATEST
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                value.checked_add(1)
            })
            .ok()
            .and_then(|previous| NonZeroU64::new(previous + 1))
            .map(Self)
            .ok_or(WgpuRenderError::Capacity("GPU epochs"))
    }

    pub const fn get(self) -> u64 {
        self.0.get()
    }

    pub const fn nonzero(self) -> NonZeroU64 {
        self.0
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum DeviceLifecycleState {
    #[default]
    Starting,
    Live(GpuEpoch),
    Lost(GpuEpoch),
    Retiring(GpuEpoch),
    Closed,
}

/// Owner-side device request and recovery state. Request identities are also the resulting epochs.
#[derive(Default)]
pub struct DeviceLifecycle {
    state: DeviceLifecycleState,
    request: Option<GpuEpoch>,
}

impl DeviceLifecycle {
    pub const fn state(&self) -> DeviceLifecycleState {
        self.state
    }

    pub fn begin_request(&mut self) -> Result<GpuEpoch, WgpuRenderError> {
        if self.state != DeviceLifecycleState::Starting || self.request.is_some() {
            return Err(WgpuRenderError::DeviceUnavailable);
        }
        let epoch = GpuEpoch::next()?;
        self.request = Some(epoch);
        Ok(epoch)
    }

    pub fn pending_request(&self) -> Option<GpuEpoch> {
        self.request
    }

    /// Release only this request. Late callbacks cannot cancel its successor.
    pub fn cancel_request(&mut self, epoch: GpuEpoch) -> bool {
        if self.request != Some(epoch) {
            return false;
        }
        self.request = None;
        true
    }

    pub fn install(&mut self, epoch: GpuEpoch) -> bool {
        if self.state != DeviceLifecycleState::Starting || self.request != Some(epoch) {
            return false;
        }
        self.request = None;
        self.state = DeviceLifecycleState::Live(epoch);
        true
    }

    pub fn lose(&mut self, epoch: GpuEpoch) -> bool {
        if self.state != DeviceLifecycleState::Live(epoch) {
            return false;
        }
        self.state = DeviceLifecycleState::Lost(epoch);
        true
    }

    pub fn retire(&mut self, epoch: GpuEpoch) -> bool {
        if !matches!(self.state, DeviceLifecycleState::Live(current) | DeviceLifecycleState::Lost(current) if current == epoch)
        {
            return false;
        }
        self.state = DeviceLifecycleState::Retiring(epoch);
        true
    }

    pub fn restart(&mut self, epoch: GpuEpoch) -> bool {
        if self.state != DeviceLifecycleState::Retiring(epoch) {
            return false;
        }
        self.state = DeviceLifecycleState::Starting;
        true
    }

    pub fn close(&mut self) {
        self.request = None;
        self.state = DeviceLifecycleState::Closed;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SubmissionTicket {
    pub epoch: GpuEpoch,
    pub serial: u64,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuWorkStatus {
    Pending,
    Complete,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Default)]
struct Settlement(Arc<AtomicU8>);

impl Settlement {
    fn status(&self) -> GpuWorkStatus {
        match self.0.load(Ordering::Acquire) {
            0 => GpuWorkStatus::Pending,
            1 => GpuWorkStatus::Complete,
            2 => GpuWorkStatus::Failed,
            _ => GpuWorkStatus::Cancelled,
        }
    }

    fn settle(&self, status: GpuWorkStatus) {
        let _ = self
            .0
            .compare_exchange(0, status as u8, Ordering::Release, Ordering::Relaxed);
    }
}

#[derive(Debug, Clone)]
pub struct GpuSubmission {
    clock: Arc<SubmissionClock>,
    ticket: SubmissionTicket,
    result: Settlement,
}

#[derive(Debug)]
struct SubmissionClock {
    retired: AtomicBool,
    submitted: nara_app::Instant,
    last_poll_ns: AtomicU64,
    unqualified: AtomicBool,
    elapsed: std::sync::OnceLock<std::time::Duration>,
}
impl SubmissionClock {
    fn observe(&self, elapsed: std::time::Duration) {
        // Native wgpu may deliver work-done only inside poll/submit. Require
        // continuous servicing within four host polling intervals. Browser
        // callbacks are dispatched by the WebGPU promise queue instead.
        let now = elapsed.as_nanos().min(u64::MAX as u128) as u64;
        let prior = self.last_poll_ns.fetch_max(now, Ordering::Relaxed);
        if !cfg!(target_family = "wasm") && now.saturating_sub(prior) > 8_000_000 {
            self.unqualified.store(true, Ordering::Release);
        }
    }
}
impl GpuSubmission {
    /// A failed proof can precede the queue drain that releases the submission's leases.
    pub(super) fn retired(&self) -> bool {
        self.clock.retired.load(Ordering::Acquire)
    }
    pub(super) fn mark_completed(&self) {
        let elapsed = self.clock.submitted.elapsed();
        self.clock.observe(elapsed);
        let _ = self.clock.elapsed.set(elapsed);
    }
    /// Queue latency to the work-done callback, including scheduling and poll latency.
    pub fn completion_latency(&self) -> Option<std::time::Duration> {
        if self.status() != GpuWorkStatus::Complete {
            return None;
        }
        let latency = self.clock.elapsed.get().copied()?;
        (!self.clock.unqualified.load(Ordering::Acquire)).then_some(latency)
    }
    pub const fn ticket(&self) -> SubmissionTicket {
        self.ticket
    }

    pub fn status(&self) -> GpuWorkStatus {
        self.result.status()
    }
}

/// Map result of an operation associated with a logical submission. Read the buffer on the owner.
#[derive(Debug)]
pub struct GpuMap {
    ticket: SubmissionTicket,
    result: Settlement,
    unavailable: Arc<AtomicBool>,
}

impl GpuMap {
    pub const fn ticket(&self) -> SubmissionTicket {
        self.ticket
    }

    pub fn status(&self, current: GpuEpoch) -> GpuWorkStatus {
        if self.ticket().epoch != current || self.unavailable.load(Ordering::Acquire) {
            return GpuWorkStatus::Cancelled;
        }
        self.result.status()
    }
}

struct PendingSubmission {
    clock: Arc<SubmissionClock>,
    result: Settlement,
    verified: bool,
    failed: bool,
    pending_maps: usize,
    retained: Vec<Box<dyn Send + Sync>>,
    #[cfg(target_arch = "wasm32")]
    proof: Option<wgpu::Buffer>,
}

struct PendingMap {
    submission: GpuSubmission,
    result: Settlement,
    mapped: Option<bool>,
    gates_submission: bool,
}

#[derive(Default)]
struct PendingWork {
    serial: u64,
    map_serial: u64,
    completed_through: u64,
    submissions: BTreeMap<u64, PendingSubmission>,
    maps: BTreeMap<u64, PendingMap>,
}

impl PendingWork {
    fn cancel(&mut self) {
        let submissions = std::mem::take(&mut self.submissions);
        for submission in submissions.values() {
            submission.result.settle(GpuWorkStatus::Cancelled);
        }
        #[cfg(all(target_arch = "wasm32", not(feature = "wasm-retire")))]
        if !submissions.is_empty() {
            retire_on_worker(submissions);
        }
        for (_, map) in std::mem::take(&mut self.maps) {
            map.result.settle(GpuWorkStatus::Cancelled);
        }
    }
}

#[derive(Default, Debug)]
struct Residency {
    live: AtomicU64,
    peak: AtomicU64,
}
/// Shared charge for one allocation, retained by its owner and outstanding submissions.
#[derive(Clone, Debug)]
pub struct ResidentBytes(Arc<AllocationBytes>);
#[derive(Debug)]
struct AllocationBytes {
    ledger: Arc<Residency>,
    bytes: u64,
}
impl Drop for AllocationBytes {
    fn drop(&mut self) {
        self.ledger.live.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}
impl ResidentBytes {
    pub fn bytes(&self) -> u64 {
        self.0.bytes
    }
}
impl GpuCallbackHub {
    pub fn track_residency(&self, bytes: u64) -> ResidentBytes {
        let ledger = self.residency.clone();
        let prior = ledger.live.fetch_add(bytes, Ordering::Relaxed);
        ledger
            .peak
            .fetch_max(prior.saturating_add(bytes), Ordering::Relaxed);
        ResidentBytes(Arc::new(AllocationBytes { ledger, bytes }))
    }
    pub(super) fn begin_residency_sample(&self) {
        self.residency.peak.store(
            self.residency.live.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
    }
    pub(super) fn peak_residency(&self) -> u64 {
        self.residency.peak.load(Ordering::Relaxed)
    }
}

/// One callback ingress and logical work ledger for an owned or borrowed WGPU device epoch.
pub struct GpuCallbackHub {
    residency: Arc<Residency>,
    epoch: GpuEpoch,
    #[cfg(test)]
    pub(super) manual_completion: AtomicBool,
    owner_active: AtomicBool,
    pub(super) ingress: Arc<CallbackIngress>,
    work: Mutex<PendingWork>,
    surface_images: Arc<AtomicUsize>,
}

impl GpuCallbackHub {
    /// Creates a new callback hub for a GPU epoch.
    pub fn new(epoch: GpuEpoch) -> Self {
        Self {
            epoch,
            #[cfg(test)]
            manual_completion: AtomicBool::new(false),
            residency: Default::default(),
            owner_active: AtomicBool::new(false),
            ingress: Arc::default(),
            work: Mutex::default(),
            surface_images: Arc::default(),
        }
    }

    pub const fn epoch(&self) -> GpuEpoch {
        self.epoch
    }

    /// Acquires the exclusive owner boundary for this hub.
    pub fn owner(&self) -> Result<GpuBoundary<'_>, WgpuRenderError> {
        if self.owner_active.swap(true, Ordering::AcqRel) {
            return Err(WgpuRenderError::GpuBoundaryBusy);
        }
        #[cfg(all(target_arch = "wasm32", not(feature = "wasm-retire")))]
        browser_retirement::enter();
        Ok(GpuBoundary(self))
    }

    pub fn has_pending_work(&self) -> bool {
        let work = lock(&self.work);
        !work.submissions.is_empty() || !work.maps.is_empty()
    }

    #[cfg(feature = "gpu-resource-stats")]
    pub(super) fn work_counts(&self) -> (usize, usize, u64) {
        let work = lock(&self.work);
        (
            work.submissions.len(),
            work.maps.len(),
            work.completed_through,
        )
    }
    /// Returns the highest completed submission serial observed by this hub.
    pub fn completed_serial(&self) -> u64 {
        lock(&self.work).completed_through
    }

    pub(super) fn check_submission_capacity(&self) -> Result<(), WgpuRenderError> {
        if lock(&self.work).submissions.len() >= 256 {
            return Err(WgpuRenderError::TargetsBusy);
        }
        Ok(())
    }
}

impl Drop for GpuCallbackHub {
    fn drop(&mut self) {
        self.ingress.unavailable.store(true, Ordering::Release);
        self.work
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .cancel();
        let retired = self.ingress.take_retired(true);
        if !retired.is_empty() {
            retire_on_worker(retired);
        }
    }
}

/// Exclusive GPU owner boundary. Callbacks can deliver events while a boundary is active.
pub struct GpuBoundary<'hub>(&'hub GpuCallbackHub);

impl GpuBoundary<'_> {
    pub(super) fn belongs_to(&self, hub: &GpuCallbackHub) -> bool {
        std::ptr::eq(self.0, hub)
    }

    /// Checks that the owning epoch has neither been lost nor closed.
    pub fn check_live(&self) -> Result<(), WgpuRenderError> {
        self.0.check_live()
    }

    pub(super) fn reserve_submission(
        &self,
        retained: Vec<Box<dyn Send + Sync>>,
    ) -> Result<GpuSubmission, WgpuRenderError> {
        self.check_live()?;
        let mut work = lock(&self.0.work);
        if work.submissions.len() >= 256 {
            return Err(WgpuRenderError::TargetsBusy);
        }
        work.serial = next_serial(work.serial)?;
        let serial = work.serial;
        let result = Settlement::default();
        let clock = Arc::new(SubmissionClock {
            retired: AtomicBool::new(false),
            submitted: nara_app::Instant::now(),
            last_poll_ns: AtomicU64::new(0),
            // Include preceding upload and compute work, even when it was
            // submitted outside the presentation host.
            unqualified: AtomicBool::new(!work.submissions.is_empty()),
            elapsed: Default::default(),
        });
        work.submissions.insert(
            serial,
            PendingSubmission {
                clock: clock.clone(),
                result: result.clone(),
                verified: false,
                failed: false,
                pending_maps: 0,
                retained,
                #[cfg(target_arch = "wasm32")]
                proof: None,
            },
        );
        Ok(GpuSubmission {
            clock,
            ticket: SubmissionTicket {
                epoch: self.0.epoch,
                serial,
            },
            result,
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn reject_submission(&self, ticket: SubmissionTicket) {
        let rejected = lock(&self.0.work).submissions.remove(&ticket.serial);
        if let Some(rejected) = rejected {
            rejected.clock.retired.store(true, Ordering::Release);
            rejected.result.settle(GpuWorkStatus::Failed);
        }
    }

    /// Tracks an acquired swapchain image so surfaces are not reconfigured while it is live.
    pub fn track_surface_image(&self) -> SurfaceImageLease {
        self.0.surface_images.fetch_add(1, Ordering::Relaxed);
        SurfaceImageLease(Arc::clone(&self.0.surface_images))
    }

    /// Fails with [`WgpuRenderError::GpuBoundaryBusy`] if any swapchain image lease is still live.
    pub fn require_no_surface_images(&self) -> Result<(), WgpuRenderError> {
        self.check_live()?;
        if self.0.surface_images.load(Ordering::Acquire) == 0 {
            Ok(())
        } else {
            Err(WgpuRenderError::GpuBoundaryBusy)
        }
    }

    pub(super) fn reserve_map(
        &self,
        submission: &GpuSubmission,
    ) -> Result<(GpuMap, u64), WgpuRenderError> {
        self.reserve_map_inner(submission, false)
    }

    pub(super) fn reserve_submission_map(
        &self,
        submission: &GpuSubmission,
    ) -> Result<(GpuMap, u64), WgpuRenderError> {
        self.reserve_map_inner(submission, true)
    }

    fn reserve_map_inner(
        &self,
        submission: &GpuSubmission,
        gates_submission: bool,
    ) -> Result<(GpuMap, u64), WgpuRenderError> {
        self.check_live()?;
        let ticket = submission.ticket();
        if ticket.epoch != self.0.epoch
            || matches!(
                submission.status(),
                GpuWorkStatus::Cancelled | GpuWorkStatus::Failed
            )
        {
            return Err(WgpuRenderError::StaleSubmission);
        }
        let mut work = lock(&self.0.work);
        let serial = next_serial(work.map_serial)?;
        let gates_submission = if gates_submission {
            let Some(pending) = work.submissions.get_mut(&ticket.serial) else {
                return Err(WgpuRenderError::StaleSubmission);
            };
            pending.pending_maps = pending
                .pending_maps
                .checked_add(1)
                .ok_or(WgpuRenderError::Capacity("GPU submission maps"))?;
            true
        } else {
            false
        };
        work.map_serial = serial;
        let result = Settlement::default();
        work.maps.insert(
            serial,
            PendingMap {
                submission: submission.clone(),
                result: result.clone(),
                mapped: None,
                gates_submission,
            },
        );
        Ok((
            GpuMap {
                ticket,
                result,
                unavailable: Arc::clone(&self.0.ingress.unavailable),
            },
            serial,
        ))
    }

    #[cfg(target_arch = "wasm32")]
    pub(super) fn set_web_proof(&self, ticket: SubmissionTicket, proof: wgpu::Buffer) {
        if let Some(pending) = lock(&self.0.work).submissions.get_mut(&ticket.serial) {
            pending.proof = Some(proof);
        }
    }

    pub(super) fn poll_once(
        &self,
        loss_probe: impl Fn() -> bool,
        poll: impl FnOnce(wgpu::PollType) -> Result<wgpu::PollStatus, wgpu::PollError>,
    ) -> Result<wgpu::PollStatus, WgpuRenderError> {
        self.collect_checking(&loss_probe)?;
        #[cfg(not(target_family = "wasm"))]
        {
            let now = nara_app::Instant::now();
            for pending in lock(&self.0.work).submissions.values() {
                let clock = &pending.clock;
                if clock.elapsed.get().is_none() {
                    clock.observe(now.saturating_duration_since(clock.submitted));
                }
            }
        }
        let polled = poll(wgpu::PollType::Poll);
        self.collect_checking(loss_probe)?;
        polled.map_err(|error| WgpuRenderError::Device(error.to_string()))
    }

    pub(super) fn collect_checking(
        &self,
        loss_probe: impl FnOnce() -> bool,
    ) -> Result<(), WgpuRenderError> {
        if self.check_live().is_ok() && loss_probe() {
            self.0.ingress.device_lost();
        }
        self.collect()
    }

    pub(super) fn collect(&self) -> Result<(), WgpuRenderError> {
        let events = std::mem::take(&mut lock(&self.0.ingress.inbox).events);
        self.check_live().inspect_err(|_| self.cancel())?;
        for event in events {
            self.check_live().inspect_err(|_| self.cancel())?;
            match event {
                #[cfg(any(test, not(target_arch = "wasm32")))]
                GpuEvent::Verified(ticket) if ticket.epoch == self.0.epoch => {
                    #[cfg(test)]
                    if self.0.manual_completion.load(Ordering::Acquire) {
                        continue;
                    }
                    self.verify(ticket, true)
                }
                #[cfg(any(test, target_arch = "wasm32"))]
                GpuEvent::QueueDrained(ticket) if ticket.epoch == self.0.epoch => {
                    let mut work = lock(&self.0.work);
                    work.completed_through = work.completed_through.max(ticket.serial);
                    drop(work);
                    self.retire_completed();
                }
                GpuEvent::Mapped { epoch, map, ok } if epoch == self.0.epoch => {
                    let mut retire = false;
                    {
                        let mut work = lock(&self.0.work);
                        if let Some(pending) = work.maps.get_mut(&map)
                            && pending.mapped.is_none()
                        {
                            pending.mapped = Some(ok);
                            if pending.gates_submission {
                                let serial = pending.submission.ticket().serial;
                                if let Some(submission) = work.submissions.get_mut(&serial) {
                                    submission.pending_maps =
                                        submission.pending_maps.saturating_sub(1);
                                    retire = submission.verified && submission.pending_maps == 0;
                                }
                            }
                        }
                    }
                    if retire {
                        self.retire_completed();
                    }
                }
                #[cfg(target_arch = "wasm32")]
                GpuEvent::VerifyWeb { ticket, ok } if ticket.epoch == self.0.epoch => {
                    let proof = lock(&self.0.work)
                        .submissions
                        .get_mut(&ticket.serial)
                        .and_then(|pending| pending.proof.take());
                    if let Some(proof) = proof {
                        let verified = ok
                            && proof
                                .get_mapped_range(..)
                                .is_ok_and(|bytes| bytes.iter().all(|byte| *byte == 0));
                        self.check_live().inspect_err(|_| self.cancel())?;
                        self.verify(ticket, verified);
                    }
                }
                _ => {}
            }
        }
        self.settle_maps().inspect_err(|_| self.cancel())?;
        drop(self.0.ingress.take_retired(false));
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn verify_for_test(&self, ticket: SubmissionTicket, ok: bool) {
        self.verify(ticket, ok);
    }

    fn verify(&self, ticket: SubmissionTicket, succeeded: bool) {
        let mut work = lock(&self.0.work);
        if self.check_live().is_err() {
            return;
        }
        if succeeded {
            work.completed_through = work.completed_through.max(ticket.serial);
            if let Some(pending) = work.submissions.get_mut(&ticket.serial) {
                pending.verified = true;
            }
        } else if let Some(pending) = work.submissions.get_mut(&ticket.serial)
            && !pending.verified
        {
            pending.failed = true;
            let _inbox = lock(&self.0.ingress.inbox);
            if self.check_live().is_ok() {
                pending.result.settle(GpuWorkStatus::Failed);
            }
        }
        drop(work);
        self.retire_completed();
    }

    fn retire_completed(&self) {
        let mut work = lock(&self.0.work);
        while work
            .submissions
            .first_key_value()
            .is_some_and(|(&serial, pending)| {
                (pending.verified && pending.pending_maps == 0)
                    || (pending.failed && serial <= work.completed_through)
            })
        {
            let inbox = lock(&self.0.ingress.inbox);
            if self.check_live().is_err() {
                break;
            }
            let Some((_, done)) = work.submissions.pop_first() else {
                break;
            };
            done.clock.retired.store(true, Ordering::Release);
            done.result.settle(if done.failed {
                GpuWorkStatus::Failed
            } else {
                GpuWorkStatus::Complete
            });
            drop(inbox);
            drop(work);
            drop(done.retained);
            work = lock(&self.0.work);
        }
    }

    fn settle_maps(&self) -> Result<(), WgpuRenderError> {
        let mut work = lock(&self.0.work);
        let _inbox = lock(&self.0.ingress.inbox);
        self.check_live()?;
        work.maps.retain(|_, pending| {
            let status = match (pending.submission.status(), pending.mapped) {
                (GpuWorkStatus::Complete, Some(true)) => GpuWorkStatus::Complete,
                (GpuWorkStatus::Complete, Some(false)) => GpuWorkStatus::Failed,
                (status @ (GpuWorkStatus::Failed | GpuWorkStatus::Cancelled), _) => status,
                _ => return true,
            };
            pending.result.settle(status);
            false
        });
        Ok(())
    }

    fn cancel(&self) {
        let mut work = lock(&self.0.work);
        let mut pending = PendingWork {
            submissions: std::mem::take(&mut work.submissions),
            maps: std::mem::take(&mut work.maps),
            ..Default::default()
        };
        drop(work);
        for submission in pending.submissions.values() {
            submission.result.settle(GpuWorkStatus::Cancelled);
        }
        for map in pending.maps.values() {
            map.result.settle(GpuWorkStatus::Cancelled);
        }
        let retired = self.0.ingress.take_retired(true);
        if !pending.submissions.is_empty() || !retired.is_empty() {
            retire_on_worker((std::mem::take(&mut pending.submissions), retired));
        }
    }

    pub(super) fn close(&self) {
        self.0.ingress.unavailable.store(true, Ordering::Release);
        lock(&self.0.ingress.inbox).events.clear();
        self.cancel();
    }
}

/// RAII lease keeping a swapchain image counted as active against its [`GpuCallbackHub`].
pub struct SurfaceImageLease(Arc<AtomicUsize>);

impl Drop for SurfaceImageLease {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

impl Drop for GpuBoundary<'_> {
    fn drop(&mut self) {
        self.0.owner_active.store(false, Ordering::Release);
        #[cfg(all(target_arch = "wasm32", not(feature = "wasm-retire")))]
        browser_retirement::leave();
    }
}

fn next_serial(serial: u64) -> Result<u64, WgpuRenderError> {
    serial
        .checked_add(1)
        .ok_or(WgpuRenderError::Capacity("GPU work serials"))
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
#[path = "../../tests/unit/gpu/work.rs"]
mod tests;
