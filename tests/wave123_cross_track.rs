#![forbid(unsafe_code)]

#[path = "wave123_cross_track/ai.rs"]
mod ai;
#[path = "wave123_cross_track/host.rs"]
mod host;
#[path = "wave123_cross_track/portable.rs"]
mod portable;
#[path = "wave123_cross_track/pose.rs"]
mod pose;
#[path = "wave123_cross_track/scenario.rs"]
mod scenario;

#[test]
fn three_seat_rollback_bulk_resync_and_presentation_proof() {
    host::run_three_seat_proof();
}

#[test]
fn fault_injection_pinpoints_exact_tick_and_subsystem_leaf() {
    host::run_forensics_proof();
}
