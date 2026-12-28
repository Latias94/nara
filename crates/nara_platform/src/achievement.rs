use crate::{AchievementKey, PlatformError, PlatformRequestId};
pub trait AchievementService {
    fn unlock(&mut self, id: PlatformRequestId, key: AchievementKey) -> Result<(), PlatformError>;
    fn query(&mut self, id: PlatformRequestId, key: AchievementKey) -> Result<(), PlatformError>;
}
