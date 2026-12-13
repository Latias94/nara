use std::time::Duration;

use crate::NetError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RollbackConfig {
    pub fixed_dt: Duration,
    pub max_rollback_ticks: u32,
    pub input_delay_ticks: u32,
    /// Seats are numbered from zero through `seat_count - 1`.
    pub seat_count: u32,
}

impl RollbackConfig {
    pub(super) fn validate(self) -> Result<(), NetError> {
        if self.fixed_dt.is_zero() || self.max_rollback_ticks == 0 {
            return Err(NetError::InvalidConfig(
                "rollback requires a positive step and window",
            ));
        }
        if !(1..=nara_input::MAX_SEAT_ACTION_MAPS as u32).contains(&self.seat_count) {
            return Err(NetError::InvalidConfig(
                "rollback seat count exceeds input capacity or is zero",
            ));
        }
        Ok(())
    }
}
