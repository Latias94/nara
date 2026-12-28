use nara_app::profiling::TraceInstant;
use nara_ecs::Resource;

/// Last fixed step in dimension D. Diagnostics are excluded from rollback.
/// Queue includes obstacle collection and ordering. Planning includes pose resolution and
/// steering preparation. Commit includes surface constraints, parenting and transform writes.
#[derive(Resource, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NavStepMetrics<const D: usize> {
    pub repath_queue_us: u64,
    pub path_planning_us: u64,
    pub spatial_index_us: u64,
    pub avoidance_us: u64,
    pub motion_commit_us: u64,
    /// Agents producing a steering intent this tick, including active crossings.
    pub active_agents: usize,
    pub searches_performed: usize,
    /// Other bodies tested against the exact avoidance range and height filters.
    pub avoidance_neighbors_tested: usize,
    /// Solves that required a least-violating fallback this tick.
    pub avoidance_infeasible: usize,
}

pub(crate) struct PhaseClock(TraceInstant);
impl PhaseClock {
    pub fn start() -> Self {
        Self(TraceInstant::now())
    }
    pub fn lap(&mut self) -> u64 {
        let now = TraceInstant::now();
        let us = now.duration_since(self.0).as_micros() as u64;
        self.0 = now;
        us
    }
}
