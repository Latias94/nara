use std::collections::BTreeMap;

use nara_ecs::Resource;

/// Maximum number of rows returned by one observation, before transport byte limits.
pub const MAX_AI_OBSERVATION_ROWS: usize = 64;

/// Numeric identifiers refer to the cooked brain, independent of debug symbols.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AiDecisionEntry {
    pub brain_hash: [u8; 32],
    pub action_id: Option<u16>,
    pub target_entity: Option<u64>,
    pub score: f32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AiSpatialEntry {
    pub field_revision: u64,
    pub influence: f32,
    pub flow: [f32; 2],
    pub eqs_candidates: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AiHtnEntry {
    pub task_id: Option<u32>,
    pub remaining_steps: u32,
    pub expansions: u32,
}

/// Position and velocity use the simulation plane in world units and units per second.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AiCrowdEntry {
    pub position: [f32; 2],
    pub velocity: [f32; 2],
    pub neighbors: u32,
}

/// One committed agent. Absent channels have no sample at this tick.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AiAgentObservation {
    pub decision: Option<AiDecisionEntry>,
    pub spatial: Option<AiSpatialEntry>,
    pub htn: Option<AiHtnEntry>,
    pub crowd: Option<AiCrowdEntry>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AiObservationSummary {
    pub tick: u64,
    pub digest: [u8; 32],
    /// All published agents, before filtering.
    pub total_agents: usize,
    /// Agents matching the requested ID and channel, before limiting.
    pub matched_agents: usize,
}

/// Entries are keyed by stable agent ID, in ascending order.
#[derive(Clone, Debug, PartialEq)]
pub struct AiObservationPage<T> {
    pub summary: AiObservationSummary,
    pub entries: Vec<(u64, T)>,
}

impl<T> AiObservationPage<T> {
    pub fn truncated(&self) -> bool {
        self.entries.len() < self.summary.matched_agents
    }
}

/// Read-only projection of one committed tick. Replace the resource on publication.
/// Consumers can query any channel with only the runtime feature enabled.
#[derive(Resource, Debug, Default)]
pub struct AiObserveSnapshotSource {
    tick: u64,
    digest: [u8; 32],
    agents: BTreeMap<u64, AiAgentObservation>,
}

impl AiObserveSnapshotSource {
    pub fn new(tick: u64, digest: [u8; 32], agents: BTreeMap<u64, AiAgentObservation>) -> Self {
        Self {
            tick,
            digest,
            agents,
        }
    }

    /// Summary rows indicate which of decision, spatial, HTN and crowd have samples.
    pub fn summary(
        &self,
        agent_id: Option<u64>,
        limit: Option<usize>,
    ) -> AiObservationPage<AiAgentObservation> {
        self.page(agent_id, limit, |agent| Some(*agent))
    }

    pub fn decision(
        &self,
        agent_id: Option<u64>,
        limit: Option<usize>,
    ) -> AiObservationPage<AiDecisionEntry> {
        self.page(agent_id, limit, |agent| agent.decision)
    }

    pub fn spatial(
        &self,
        agent_id: Option<u64>,
        limit: Option<usize>,
    ) -> AiObservationPage<AiSpatialEntry> {
        self.page(agent_id, limit, |agent| agent.spatial)
    }

    pub fn htn(
        &self,
        agent_id: Option<u64>,
        limit: Option<usize>,
    ) -> AiObservationPage<AiHtnEntry> {
        self.page(agent_id, limit, |agent| agent.htn)
    }

    pub fn crowd(
        &self,
        agent_id: Option<u64>,
        limit: Option<usize>,
    ) -> AiObservationPage<AiCrowdEntry> {
        self.page(agent_id, limit, |agent| agent.crowd)
    }

    fn page<T>(
        &self,
        agent_id: Option<u64>,
        limit: Option<usize>,
        project: impl Fn(&AiAgentObservation) -> Option<T>,
    ) -> AiObservationPage<T> {
        let limit = limit
            .unwrap_or(MAX_AI_OBSERVATION_ROWS)
            .min(MAX_AI_OBSERVATION_ROWS);
        let mut entries = Vec::new();
        let mut matched_agents = 0;
        for (&id, agent) in self
            .agents
            .range(agent_id.unwrap_or(0)..=agent_id.unwrap_or(u64::MAX))
        {
            if let Some(entry) = project(agent) {
                matched_agents += 1;
                if entries.len() < limit {
                    entries.push((id, entry));
                }
            }
        }
        AiObservationPage {
            summary: AiObservationSummary {
                tick: self.tick,
                digest: self.digest,
                total_agents: self.agents.len(),
                matched_agents,
            },
            entries,
        }
    }
}

#[test]
fn filter_before_limiting_and_preserve_counts() {
    let mut agents = (0..100)
        .map(|id| (id, AiAgentObservation::default()))
        .collect::<BTreeMap<_, _>>();
    agents.insert(
        u64::MAX,
        AiAgentObservation {
            decision: Some(Default::default()),
            spatial: Some(Default::default()),
            htn: Some(Default::default()),
            crowd: Some(Default::default()),
        },
    );
    let source = AiObserveSnapshotSource::new(7, [3; 32], agents);
    let page = source.summary(None, Some(usize::MAX));
    assert_eq!(page.entries.len(), MAX_AI_OBSERVATION_ROWS);
    assert!(page.truncated());
    assert_eq!(page.summary.total_agents, 101);
    assert_eq!(page.entries[0].0, 0);
    assert_eq!(source.decision(None, Some(1)).entries[0].0, u64::MAX);
    assert_eq!(source.spatial(Some(u64::MAX), None).summary.tick, 7);
    assert!(source.htn(Some(0), None).entries.is_empty());
    assert!(source.crowd(None, Some(0)).truncated());
}
