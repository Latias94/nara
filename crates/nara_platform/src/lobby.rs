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
