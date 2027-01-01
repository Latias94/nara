use std::collections::BTreeMap;

use nara_ecs::Resource;

/// Maximum number of rows returned by one observation, before transport byte limits.
pub const MAX_AI_OBSERVATION_ROWS: usize = 64;

/// Lifecycle state of the published AI observation snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AiObserveStatus {
    /// No committed AI tick has been published (or the runtime was removed/reset).
    #[default]
    Uninitialized,
    /// Snapshot matches the latest committed AI simulation tick.
    Live,
    /// The AI runtime faulted; published projections have been cleared until restored.
    Faulted,
}

/// Numeric identifiers refer to the cooked brain, independent of debug symbols.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AiDecisionEntry {
    pub channel: u8,
    pub brain_hash: [u8; 32],
    pub action_id: Option<u16>,
    pub target_entity: Option<u64>,
    /// Winning utility score when a proposal was evaluated this tick; `None` on renewal or idle.
    pub score: Option<f32>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AiSpatialEntry {
    pub field_revision: u64,
    pub influence: f32,
    /// Local step or unit portal direction. Vertical portals use signed Y.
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
    /// Local neighbor count when sampled; `None` when neighbor counts are not collected.
    pub neighbors: Option<u32>,
}

/// One committed core AI agent. Absent channels have no sample at this tick.
/// Crowd units live in a separate namespace so `CrowdUnitId` never collides with `AgentId`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AiAgentObservation {
    /// Committed decisions sorted by `channel` (one entry per active channel, or one idle entry).
    pub decisions: Vec<AiDecisionEntry>,
    pub spatial: Option<AiSpatialEntry>,
    pub htn: Option<AiHtnEntry>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AiObservationSummary {
    pub status: AiObserveStatus,
    pub tick: u64,
    pub digest: [u8; 32],
    /// Cumulative local edge delivery attempts suppressed by ledger capacity.
    pub ledger_pressure_events: u64,
    /// All published core AI agents, before filtering.
    pub total_agents: usize,
    /// All published crowd units, before filtering.
    pub total_crowd_units: usize,
    /// Entries matching the requested ID and channel, before limiting.
    pub matched_agents: usize,
}

/// Entries are keyed by stable agent ID (or crowd unit ID in `crowd`), in ascending order.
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
/// Consumers can query any channel in `O(limit + log N)` with only the `runtime` feature enabled.
#[derive(Resource, Debug, Default)]
pub struct AiObserveSnapshotSource {
    status: AiObserveStatus,
    tick: u64,
    digest: [u8; 32],
    ledger_pressure_events: u64,
    agents: BTreeMap<u64, AiAgentObservation>,
    crowd_units: BTreeMap<u64, AiCrowdEntry>,
    decision_index: Vec<(u64, usize)>,
    spatial_ids: Vec<u64>,
    htn_ids: Vec<u64>,
}

impl AiObserveSnapshotSource {
    pub fn new(
        tick: u64,
        digest: [u8; 32],
        mut agents: BTreeMap<u64, AiAgentObservation>,
        crowd_units: BTreeMap<u64, AiCrowdEntry>,
    ) -> Self {
        let mut decision_index = Vec::new();
        let mut spatial_ids = Vec::new();
        let mut htn_ids = Vec::new();
        for (&id, agent) in &mut agents {
            // The kernel emits one decision per channel. Public callers may
            // supply ties, so order those by the complete decision identity.
            agent.decisions.sort_unstable_by_key(|d| {
                (
                    d.channel,
                    d.action_id,
                    d.target_entity,
                    d.score.map(f32::to_bits),
                    d.brain_hash,
                )
            });
            for idx in 0..agent.decisions.len() {
                decision_index.push((id, idx));
            }
            if agent.spatial.is_some() {
                spatial_ids.push(id);
            }
            if agent.htn.is_some() {
                htn_ids.push(id);
            }
        }
        Self {
            status: AiObserveStatus::Live,
            tick,
            digest,
            ledger_pressure_events: 0,
            agents,
            crowd_units,
            decision_index,
            spatial_ids,
            htn_ids,
        }
    }

    /// Publish an explicit faulted status with cleared rows after a fixed-step failure.
    pub fn faulted(tick: u64, digest: [u8; 32]) -> Self {
        Self {
            status: AiObserveStatus::Faulted,
            tick,
            digest,
            ..Self::default()
        }
    }

    pub(crate) fn with_ledger_pressure(mut self, events: u64) -> Self {
        self.ledger_pressure_events = events;
        self
    }

    pub const fn status(&self) -> AiObserveStatus {
        self.status
    }

    fn summary_header(&self, matched_agents: usize) -> AiObservationSummary {
        AiObservationSummary {
            status: self.status,
            tick: self.tick,
            digest: self.digest,
            ledger_pressure_events: self.ledger_pressure_events,
            total_agents: self.agents.len(),
            total_crowd_units: self.crowd_units.len(),
            matched_agents,
        }
    }

    fn clamp_limit(limit: Option<usize>) -> usize {
        limit
            .unwrap_or(MAX_AI_OBSERVATION_ROWS)
            .min(MAX_AI_OBSERVATION_ROWS)
    }

    /// Summary rows indicate which of decision, spatial, and HTN have samples for core agents.
    pub fn summary(
        &self,
        agent_id: Option<u64>,
        limit: Option<usize>,
    ) -> AiObservationPage<AiAgentObservation> {
        let limit = Self::clamp_limit(limit);
        let (matched, entries) = match agent_id {
            Some(id) => match self.agents.get(&id) {
                Some(agent) => (
                    1,
                    if limit > 0 {
                        vec![(id, agent.clone())]
                    } else {
                        Vec::new()
                    },
                ),
                None => (0, Vec::new()),
            },
            None => (
                self.agents.len(),
                self.agents
                    .iter()
                    .take(limit)
                    .map(|(&id, agent)| (id, agent.clone()))
                    .collect(),
            ),
        };
        AiObservationPage {
            summary: self.summary_header(matched),
            entries,
        }
    }

    /// Decision rows emit one entry per `(agent_id, channel)` in ascending order.
    pub fn decision(
        &self,
        agent_id: Option<u64>,
        limit: Option<usize>,
    ) -> AiObservationPage<AiDecisionEntry> {
        let limit = Self::clamp_limit(limit);
        let (matched, entries) = match agent_id {
            Some(id) => match self.agents.get(&id) {
                Some(agent) => (
                    agent.decisions.len(),
                    agent
                        .decisions
                        .iter()
                        .take(limit)
                        .copied()
                        .map(|d| (id, d))
                        .collect(),
                ),
                None => (0, Vec::new()),
            },
            None => (
                self.decision_index.len(),
                self.decision_index
                    .iter()
                    .take(limit)
                    .map(|&(id, idx)| (id, self.agents[&id].decisions[idx]))
                    .collect(),
            ),
        };
        AiObservationPage {
            summary: self.summary_header(matched),
            entries,
        }
    }

    pub fn spatial(
        &self,
        agent_id: Option<u64>,
        limit: Option<usize>,
    ) -> AiObservationPage<AiSpatialEntry> {
        let limit = Self::clamp_limit(limit);
        let (matched, entries) = match agent_id {
            Some(id) => match self.agents.get(&id).and_then(|a| a.spatial) {
                Some(entry) => (
                    1,
                    if limit > 0 {
                        vec![(id, entry)]
                    } else {
                        Vec::new()
                    },
                ),
                None => (0, Vec::new()),
            },
            None => (
                self.spatial_ids.len(),
                self.spatial_ids
                    .iter()
                    .take(limit)
                    .filter_map(|&id| self.agents[&id].spatial.map(|e| (id, e)))
                    .collect(),
            ),
        };
        AiObservationPage {
            summary: self.summary_header(matched),
            entries,
        }
    }

    pub fn htn(
        &self,
        agent_id: Option<u64>,
        limit: Option<usize>,
    ) -> AiObservationPage<AiHtnEntry> {
        let limit = Self::clamp_limit(limit);
        let (matched, entries) = match agent_id {
            Some(id) => match self.agents.get(&id).and_then(|a| a.htn) {
                Some(entry) => (
                    1,
                    if limit > 0 {
                        vec![(id, entry)]
                    } else {
                        Vec::new()
                    },
                ),
                None => (0, Vec::new()),
            },
            None => (
                self.htn_ids.len(),
                self.htn_ids
                    .iter()
                    .take(limit)
                    .filter_map(|&id| self.agents[&id].htn.map(|e| (id, e)))
                    .collect(),
            ),
        };
        AiObservationPage {
            summary: self.summary_header(matched),
            entries,
        }
    }

    /// Crowd rows query the independent `crowd_units` namespace keyed by `CrowdUnitId`.
    pub fn crowd(
        &self,
        unit_id: Option<u64>,
        limit: Option<usize>,
    ) -> AiObservationPage<AiCrowdEntry> {
        let limit = Self::clamp_limit(limit);
        let (matched, entries) = match unit_id {
            Some(id) => match self.crowd_units.get(&id) {
                Some(&entry) => (
                    1,
                    if limit > 0 {
                        vec![(id, entry)]
                    } else {
                        Vec::new()
                    },
                ),
                None => (0, Vec::new()),
            },
            None => (
                self.crowd_units.len(),
                self.crowd_units
                    .iter()
                    .take(limit)
                    .map(|(&id, &entry)| (id, entry))
                    .collect(),
            ),
        };
        AiObservationPage {
            summary: self.summary_header(matched),
            entries,
        }
    }
}

#[test]
fn filter_before_limiting_and_keep_crowd_namespace_separate() {
    let mut agents = (0..100)
        .map(|id| (id, AiAgentObservation::default()))
        .collect::<BTreeMap<_, _>>();
    agents.insert(
        u64::MAX,
        AiAgentObservation {
            decisions: vec![
                AiDecisionEntry {
                    channel: 2,
                    action_id: Some(9),
                    score: Some(0.8),
                    ..Default::default()
                },
                AiDecisionEntry {
                    channel: 0,
                    action_id: Some(3),
                    score: None,
                    ..Default::default()
                },
            ],
            spatial: Some(Default::default()),
            htn: Some(Default::default()),
        },
    );
    let mut crowd_units = BTreeMap::new();
    crowd_units.insert(
        u64::MAX,
        AiCrowdEntry {
            position: [1.0, 2.0],
            velocity: [0.5, 0.0],
            neighbors: None,
        },
    );
    let source = AiObserveSnapshotSource::new(7, [3; 32], agents, crowd_units);
    assert_eq!(source.status(), AiObserveStatus::Live);
    let page = source.summary(None, Some(usize::MAX));
    assert_eq!(page.entries.len(), MAX_AI_OBSERVATION_ROWS);
    assert!(page.truncated());
    assert_eq!(page.summary.total_agents, 101);
    assert_eq!(page.summary.total_crowd_units, 1);
    assert_eq!(page.entries[0].0, 0);
    let decisions = source.decision(None, Some(1));
    assert_eq!(decisions.summary.matched_agents, 2);
    assert_eq!(decisions.entries.len(), 1);
    assert_eq!(decisions.entries[0].0, u64::MAX);
    assert_eq!(decisions.entries[0].1.channel, 0);
    assert!(decisions.truncated());
    assert_eq!(source.spatial(Some(u64::MAX), None).summary.tick, 7);
    assert!(source.htn(Some(0), None).entries.is_empty());
    assert!(source.crowd(None, Some(0)).truncated());
    assert_eq!(
        source.crowd(Some(u64::MAX), None).entries[0].1.neighbors,
        None
    );
    let faulted = AiObserveSnapshotSource::faulted(9, [0; 32]);
    assert_eq!(faulted.status(), AiObserveStatus::Faulted);
    assert_eq!(faulted.summary(None, None).summary.total_agents, 0);
}

#[test]
fn decision_pages_have_deterministic_channel_ties() {
    let sample = |channel, action| AiDecisionEntry {
        channel,
        action_id: Some(action),
        ..Default::default()
    };
    let page = |decisions| {
        AiObserveSnapshotSource::new(
            1,
            [0; 32],
            BTreeMap::from([(
                1,
                AiAgentObservation {
                    decisions,
                    ..Default::default()
                },
            )]),
            BTreeMap::new(),
        )
        .decision(None, Some(2))
    };
    let [a, b, c] = [sample(1, 2), sample(1, 1), sample(0, 3)];
    assert_eq!(page(vec![a, b, c]), page(vec![c, b, a]));
    assert_eq!(page(vec![a, b, c]).entries, vec![(1, c), (1, b)]);
}
