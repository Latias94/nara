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
    /// Owners submitted to ORCA, counted once even on retry.
    pub submitted_agents: usize,
    /// All active inputs passed to Hodox across calls, including retries.
    pub hodox_batch_members: usize,
    /// Computed peer outputs discarded because only the owner's frame is authoritative.
    pub discarded_outputs: usize,
    /// Repeated solves after lifting a waypoint speed cap.
    pub retries: usize,
    /// Wall fragments submitted across calls, including retries.
    pub submitted_walls: usize,
}

#[derive(Default)]
pub(crate) struct OrcaWork {
    pub submitted_agents: usize,
    pub hodox_batch_members: usize,
    pub discarded_outputs: usize,
    pub retries: usize,
    pub submitted_walls: usize,
}

impl<const D: usize> NavStepMetrics<D> {
    pub(crate) fn add_work(&mut self, work: &OrcaWork) {
        self.submitted_agents += work.submitted_agents;
        self.hodox_batch_members += work.hodox_batch_members;
        self.discarded_outputs += work.discarded_outputs;
        self.retries += work.retries;
        self.submitted_walls += work.submitted_walls;
    }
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
