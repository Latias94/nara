use crate::{PlatformError, PlatformProviderId, PlatformRequestId};
/// Opaque invitation for game-owned session validation. Never log the descriptor.
#[derive(Clone, PartialEq, Eq)]
pub struct JoinRequest {
    pub provider: PlatformProviderId,
    pub lobby: String,
    pub join_descriptor: Vec<u8>,
}
pub trait LobbyService {
    fn invite(
        &mut self,
        id: PlatformRequestId,
        lobby: String,
        user: String,
    ) -> Result<(), PlatformError>;
}

pub(crate) struct Account {
    pub provider: String,
    pub generation: u64,
    pub clock: crate::AccountClock,
}
/// A provider-scoped invite whose account can be revoked after ECS projection.
#[derive(Clone)]
pub struct StagedJoin {
    pub account_generation: u64,
    pub request: JoinRequest,
    pub(crate) account: std::sync::Weak<Account>,
}
impl StagedJoin {
    pub fn provider_id(&self) -> &str {
        &self.request.provider
    }
    pub fn is_current(&self) -> bool {
        self.account.upgrade().is_some_and(|a| {
            a.provider == self.request.provider
                && a.generation == self.account_generation
                && a.clock.generation() == a.generation
        })
    }
}
impl std::ops::Deref for StagedJoin {
    type Target = JoinRequest;
    fn deref(&self) -> &JoinRequest {
        &self.request
    }
}
