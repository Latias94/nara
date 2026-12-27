//! Single-source-of-truth checked timeline mapping between Reelback frames and Nara fixed ticks.
//!
//! Boundary invariant:
//! - Startup completed: `BeforeFrame(0)` == `FixedTime::tick() == 0`.
//! - Stepping `BeforeFrame(F)` runs Nara fixed tick `F + 1` and finishes at `CompletedTick(F)`.
//! - Settled horizon `CompletedTick(T)` corresponds to Nara / Krisix `Tick(T + 1)`.

use crate::NetError;

#[cfg(feature = "rooms")]
pub use reelback_core::timeline::{BeforeFrame, CompletedTick};

/// Advances a Nara fixed tick by exactly one step with overflow checking.
pub fn next_nara_tick(tick: u64) -> Result<u64, NetError> {
    tick.checked_add(1)
        .ok_or(NetError::TimelineOverflow("nara fixed tick overflow"))
}

/// Maps a Reelback pre-step frame `BeforeFrame(F)` to the Nara `FixedTime::tick()` (`F + 1`)
/// executed by that step.
pub fn before_frame_to_nara_tick(before_frame: u64) -> Result<u64, NetError> {
    before_frame
        .checked_add(1)
        .ok_or(NetError::TimelineOverflow(
            "BeforeFrame -> Nara tick overflow",
        ))
}

/// Maps a completed Nara `FixedTime::tick()` (`>= 1`) back to Reelback `CompletedTick(T = tick - 1)`.
pub fn nara_tick_to_completed_tick(nara_tick: u64) -> Result<u64, NetError> {
    nara_tick.checked_sub(1).ok_or(NetError::TimelineOverflow(
        "Nara tick 0 has no CompletedTick",
    ))
}

/// Maps a Reelback settled `CompletedTick(T)` to the Nara / Krisix settled tick `T + 1`.
pub fn completed_tick_to_nara_tick(completed_tick: u64) -> Result<u64, NetError> {
    completed_tick
        .checked_add(1)
        .ok_or(NetError::TimelineOverflow(
            "CompletedTick -> Nara settled tick overflow",
        ))
}

/// Maps a Reelback `CompletedTick(T)` to the next pre-step frame `BeforeFrame(T + 1)`.
pub fn completed_tick_to_next_before(completed_tick: u64) -> Result<u64, NetError> {
    completed_tick
        .checked_add(1)
        .ok_or(NetError::TimelineOverflow(
            "CompletedTick -> next BeforeFrame overflow",
        ))
}

/// Maps a Reelback `BeforeFrame` to the Nara `FixedTime::tick()` executed during that step.
#[cfg(feature = "rooms")]
pub fn before_frame_nara_tick(frame: BeforeFrame) -> Result<u64, NetError> {
    before_frame_to_nara_tick(frame.get())
}

/// Maps a Nara `FixedTime::tick()` (at a completed boundary before stepping) directly to
/// Reelback's `BeforeFrame`.
#[cfg(feature = "rooms")]
pub const fn nara_tick_as_before_frame(nara_tick: u64) -> BeforeFrame {
    BeforeFrame(nara_tick)
}

/// Maps a Reelback `CompletedTick` to Nara / Krisix settled `Tick(T + 1)`.
#[cfg(feature = "rooms")]
pub fn settled_to_nara_tick(completed: CompletedTick) -> Result<u64, NetError> {
    completed_tick_to_nara_tick(completed.0)
}

/// Maps a completed Nara `FixedTime::tick()` (`>= 1`) to Reelback `CompletedTick`.
#[cfg(feature = "rooms")]
pub fn nara_tick_as_completed_tick(nara_tick: u64) -> Result<CompletedTick, NetError> {
    Ok(CompletedTick(nara_tick_to_completed_tick(nara_tick)?))
}

/// Maps a Reelback `CompletedTick(T)` to `BeforeFrame(T + 1)` for Mode B patch boundaries.
#[cfg(feature = "rooms")]
pub fn completed_next_before(completed: CompletedTick) -> Result<BeforeFrame, NetError> {
    Ok(BeforeFrame(completed_tick_to_next_before(completed.0)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tick_mapping_is_consistent_across_boundaries() {
        assert_eq!(before_frame_to_nara_tick(0).unwrap(), 1);
        assert_eq!(nara_tick_to_completed_tick(1).unwrap(), 0);
        assert_eq!(completed_tick_to_nara_tick(0).unwrap(), 1);
        assert_eq!(completed_tick_to_next_before(0).unwrap(), 1);
        assert_eq!(before_frame_to_nara_tick(136).unwrap(), 137);
        assert_eq!(nara_tick_to_completed_tick(137).unwrap(), 136);
        assert_eq!(completed_tick_to_nara_tick(136).unwrap(), 137);
    }

    #[test]
    fn tick_mapping_rejects_underflow_and_overflow() {
        assert!(matches!(
            nara_tick_to_completed_tick(0),
            Err(NetError::TimelineOverflow(_))
        ));
        assert!(matches!(
            next_nara_tick(u64::MAX),
            Err(NetError::TimelineOverflow(_))
        ));
        assert!(matches!(
            before_frame_to_nara_tick(u64::MAX),
            Err(NetError::TimelineOverflow(_))
        ));
        assert!(matches!(
            completed_tick_to_nara_tick(u64::MAX),
            Err(NetError::TimelineOverflow(_))
        ));
        assert!(matches!(
            completed_tick_to_next_before(u64::MAX),
            Err(NetError::TimelineOverflow(_))
        ));
    }

    #[cfg(feature = "rooms")]
    #[test]
    fn reelback_typed_timeline_helpers_round_trip() {
        let frame = nara_tick_as_before_frame(136);
        assert_eq!(before_frame_nara_tick(frame).unwrap(), 137);
        let completed = nara_tick_as_completed_tick(137).unwrap();
        assert_eq!(completed, CompletedTick(136));
        assert_eq!(settled_to_nara_tick(completed).unwrap(), 137);
        assert_eq!(completed_next_before(completed).unwrap(), BeforeFrame(137));
    }
}
