use crate::{PlatformError, PlatformRequestId};
pub trait UserIdentityService {
    fn refresh(&mut self, id: PlatformRequestId) -> Result<(), PlatformError>;
}
