use crate::*;
use std::{
    cell::RefCell,
    sync::{
        Arc, RwLock,
        atomic::{AtomicU64, Ordering},
    },
};

#[derive(Default)]
struct ClockState {
    published: AtomicU64,
    gate: RwLock<()>,
}

thread_local! {
    static ACTIVE_CLOCKS: RefCell<Vec<*const ClockState>> = const { RefCell::new(Vec::new()) };
}

// Reject recursion before attempting a potentially blocking lock. Other threads
// still wait for normal submissions and independent providers can nest.
struct ClockScope;
impl ClockScope {
    fn enter(clock: &ClockState) -> Result<Self, PlatformError> {
        ACTIVE_CLOCKS.with_borrow_mut(|active| {
            let key = std::ptr::from_ref(clock);
            if active.contains(&key) {
                return Err(PlatformError::InvalidAdapter);
            }
            active.push(key);
            Ok(Self)
        })
    }
}
impl Drop for ClockScope {
    fn drop(&mut self) {
        ACTIVE_CLOCKS.with_borrow_mut(|active| {
            active.pop();
        });
    }
}

/// Shared by all service handles for one provider. Switches exclude the short
/// synchronous SDK enqueue. Never perform I/O or switch accounts inside enqueue.
#[derive(Clone, Default)]
pub struct AccountClock(Arc<ClockState>);
impl AccountClock {
    /// The last successfully installed generation, including during installation.
    pub fn generation(&self) -> u64 {
        self.0.published.load(Ordering::Acquire)
    }
    pub(crate) fn is_current(&self, generation: u64) -> bool {
        // An install may have changed SDK state without publishing yet.
        self.0
            .gate
            .try_read()
            .is_ok_and(|_guard| self.generation() == generation)
    }
    /// Replace the SDK account while submissions are excluded.
    ///
    /// # Panics
    /// Panics on recursive switching, a previous failed install or exhaustion.
    /// An unwinding install permanently rejects submissions on this clock.
    pub fn switch(&self, install: impl FnOnce(u64)) {
        let _scope = ClockScope::enter(&self.0).expect("recursive account switch");
        let _guard = self.0.gate.write().expect("failed account installation");
        let next = self
            .generation()
            .checked_add(1)
            .expect("account generation exhausted");
        install(next);
        self.0.published.store(next, Ordering::Release);
    }
    pub(crate) fn submit(
        &self,
        expected: u64,
        enqueue: impl FnOnce() -> Result<(), PlatformError>,
    ) -> Result<(), PlatformError> {
        let _scope = ClockScope::enter(&self.0)?;
        let _guard = self
            .0
            .gate
            .read()
            .map_err(|_| PlatformError::InvalidAdapter)?;
        if self.generation() != expected {
            return Err(PlatformError::StaleAccount);
        }
        enqueue()
    }
}
/// Implementations must never wait for I/O. Retain undelivered callbacks for the next poll.
pub trait PlatformEventSource {
    fn poll(
        &mut self,
        budget: PlatformPollBudget,
        sink: &mut PlatformEventSink<'_>,
    ) -> Result<(), PlatformError>;
}
/// Service calls enqueue work. An accepted call owes one completion, an error none.
/// Advance account generation monotonically before servicing a different account.
pub trait PlatformAdapter: PlatformEventSource {
    fn provider(&self) -> PlatformProviderId;
    /// Shared generation counter. Publish account changes before making the new
    /// account visible, including changes between host polls.
    fn account_clock(&self) -> crate::AccountClock;
    fn account_generation(&self) -> u64 {
        self.account_clock().generation()
    }
    fn capabilities(&self) -> PlatformCapabilities;
    fn identity(&mut self) -> Option<&mut dyn UserIdentityService> {
        None
    }
    fn achievements(&mut self) -> Option<&mut dyn AchievementService> {
        None
    }
    fn presence(&mut self) -> Option<&mut dyn PresenceService> {
        None
    }
    fn lobby(&mut self) -> Option<&mut dyn LobbyService> {
        None
    }
    fn cloud(&mut self) -> Option<&mut dyn CloudStorageService> {
        None
    }
}
pub(crate) fn validate(
    adapter: &mut dyn PlatformAdapter,
) -> Result<ProviderCapabilities, PlatformError> {
    // Retry once when capability collection straddles an SDK account switch.
    let clock = adapter.account_clock();
    for _ in 0..2 {
        if clock.0.gate.is_poisoned() {
            return Err(PlatformError::InvalidAdapter);
        }
        let generation = adapter.account_generation();
        if !clock.is_current(generation) {
            continue;
        }
        // Adapter callbacks may themselves initiate a switch. Never hold the gate across them.
        let c = capabilities(adapter);
        if clock.is_current(generation) {
            return Ok(ProviderCapabilities {
                capabilities: c?,
                account_generation: generation,
            });
        }
    }
    Err(PlatformError::StaleAccount)
}
fn capabilities(adapter: &mut dyn PlatformAdapter) -> Result<PlatformCapabilities, PlatformError> {
    let c = adapter.capabilities();
    use CapabilityStatus::Available;
    if (c.identity == Available && adapter.identity().is_none())
        || (c.achievements == Available && adapter.achievements().is_none())
        || (c.presence == Available && adapter.presence().is_none())
        || (c.lobby == Available && adapter.lobby().is_none())
        || (c.cloud == Available && adapter.cloud().is_none())
    {
        return Err(PlatformError::InvalidAdapter);
    }
    Ok(c)
}
