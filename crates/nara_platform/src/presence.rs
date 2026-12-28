use crate::{PlatformError, PlatformRequestId};
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdatePresence {
    pub user: String,
    pub status: String,
}
pub trait PresenceService {
    fn update(
        &mut self,
        id: PlatformRequestId,
        presence: UpdatePresence,
    ) -> Result<(), PlatformError>;
}
