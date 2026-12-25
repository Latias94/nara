//! Drive paused development sessions and verify game-owned replay logs.

mod driver;
mod input;
#[cfg(feature = "replay")]
mod verification;

pub use driver::{
    Recording, ReplayDivergence, ReplayDriveError, ResumableReplayReceipt, continue_tick,
    drive_resumable_replay,
};
#[cfg(feature = "replay")]
pub use verification::{
    ReplayOutcome, ReplayRunOptions, ReplayTolerancePolicy, ReplayVerification, WASM_REPLAY_RUNNER,
    compare_logs, read_recording, run_project,
};
