use crate::*;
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
    fn account_clock(&self) -> std::sync::Arc<std::sync::atomic::AtomicU64>;
    fn account_generation(&self) -> u64 {
        self.account_clock()
            .load(std::sync::atomic::Ordering::Acquire)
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
    for _ in 0..2 {
        let generation = adapter.account_generation();
        let c = capabilities(adapter)?;
        if adapter.account_generation() == generation {
            return Ok(ProviderCapabilities {
                capabilities: c,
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
