use super::{Arc, DevRuntimeProviders};
use nara_ai::{
    AiObservationPage, AiObserveSnapshotSource, AiObserveStatus, MAX_AI_OBSERVATION_ROWS,
};
use nara_dev_protocol::session_rpc::*;
use nara_ecs::World;
use serde_json::{Value, json};

pub(super) fn install(p: &mut DevRuntimeProviders) {
    p.register_observe_view(ObserveView::Ai, Arc::new(observe));
}

fn hex(bytes: [u8; 32]) -> String {
    use std::fmt::Write;
    let mut result = String::with_capacity(64);
    for byte in bytes {
        write!(result, "{byte:02x}").unwrap();
    }
    result
}

fn observe(
    w: &World,
    q: &ObserveRequest,
    stamp: SessionSampleStamp,
) -> Result<ObserveResponse, String> {
    let empty = AiObserveSnapshotSource::default();
    let source = w
        .get_resource::<AiObserveSnapshotSource>()
        .unwrap_or(&empty);
    let query = q.filter.ai.unwrap_or_default();
    let id = query.agent_id;
    let budget = q
        .max_bytes
        .unwrap_or(DEFAULT_OBSERVE_SUMMARY_BYTES)
        .min(MAX_OBSERVE_FOCUSED_BYTES) as usize;
    let limit = Some(
        query
            .limit
            .or(q.filter.limit)
            .unwrap_or(MAX_AI_OBSERVATION_ROWS)
            .min(MAX_AI_OBSERVATION_ROWS),
    );
    let output = PageWriter {
        stamp,
        budget,
        mode: query.mode,
    };
    match query.mode {
        AiObserveMode::Summary => output.write(source.summary(id, limit), |id, a| {
            json!({
                "agent_id": id,
                "decision": !a.decisions.is_empty(),
                "decision_channels": a.decisions.len(),
                "spatial": a.spatial.is_some(),
                "htn": a.htn.is_some()
            })
        }),
        AiObserveMode::Decision => output.write(source.decision(id, limit), |id, a| {
            json!({
                "agent_id": id, "channel": a.channel, "brain_hash": hex(a.brain_hash),
                "action_id": a.action_id, "target_entity": a.target_entity, "score": a.score
            })
        }),
        AiObserveMode::Spatial => output.write(source.spatial(id, limit), |id, a| {
            json!({
                "agent_id": id, "field_revision": a.field_revision, "influence": a.influence,
                "flow": a.flow, "eqs_candidates": a.eqs_candidates
            })
        }),
        AiObserveMode::Htn => output.write(source.htn(id, limit), |id, a| {
            json!({
                "agent_id": id, "task_id": a.task_id, "remaining_steps": a.remaining_steps,
                "expansions": a.expansions
            })
        }),
        AiObserveMode::Crowd => output.write(source.crowd(id, limit), |id, a| {
            json!({
                "unit_id": id, "position": a.position, "velocity": a.velocity,
                "neighbors": a.neighbors
            })
        }),
    }
}

struct PageWriter {
    stamp: SessionSampleStamp,
    budget: usize,
    mode: AiObserveMode,
}
impl PageWriter {
    fn write<T>(
        &self,
        page: AiObservationPage<T>,
        row: impl Fn(u64, T) -> Value,
    ) -> Result<ObserveResponse, String> {
        let s = page.summary;
        let status = match s.status {
            AiObserveStatus::Uninitialized => "uninitialized",
            AiObserveStatus::Live => "live",
            AiObserveStatus::Faulted => "faulted",
        };
        let mut response = ObserveResponse {
            stamp: self.stamp,
            view: ObserveView::Ai,
            total_items: s.matched_agents,
            truncated: false,
            data: json!({
                "status": status,
                "mode": self.mode, "tick": s.tick, "digest": hex(s.digest),
                "total_agents": s.total_agents,
                "total_crowd_units": s.total_crowd_units,
                "matched_agents": s.matched_agents,
                "ledger_pressure_events": s.ledger_pressure_events,
                "truncated": false, "items": []
            }),
        };
        // Account for the full RPC envelope once. Both false flags can only shrink.
        let overhead = serde_json::to_vec(&SessionRpcResponse::Observe(response.clone()))
            .map_err(|e| e.to_string())?
            .len();
        let mut remaining = self.budget.saturating_sub(overhead);
        let items = response.data["items"].as_array_mut().unwrap();
        for (id, a) in page.entries {
            let item = row(id, a);
            let bytes = serde_json::to_vec(&item).map_err(|e| e.to_string())?.len()
                + usize::from(!items.is_empty());
            if bytes > remaining {
                break;
            }
            remaining -= bytes;
            items.push(item);
        }
        response.truncated = items.len() < s.matched_agents;
        response.data["truncated"] = json!(response.truncated);
        Ok(response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_ai::*;
    fn sample(
        w: &World,
        mode: AiObserveMode,
        agent_id: Option<u64>,
        limit: Option<usize>,
        max_bytes: Option<u32>,
    ) -> ObserveResponse {
        let mut providers = DevRuntimeProviders::default();
        install(&mut providers);
        let q = ObserveRequest {
            view: ObserveView::Ai,
            filter: ObserveFilter {
                ai: Some(AiObserveQuery {
                    mode,
                    agent_id,
                    limit,
                }),
                ..Default::default()
            },
            fence: None,
            max_bytes,
        };
        providers.observe_views[&ObserveView::Ai](w, &q, SessionSampleStamp::default()).unwrap()
    }
    fn fixture(n: u64) -> World {
        let mut w = World::new();
        let a = AiAgentObservation {
            decisions: vec![AiDecisionEntry {
                channel: 0,
                action_id: Some(9),
                target_entity: Some(u64::MAX),
                score: Some(0.75),
                ..Default::default()
            }],
            spatial: Some(Default::default()),
            htn: Some(Default::default()),
        };
        let crowd = (1..=n)
            .map(|i| {
                (
                    i,
                    AiCrowdEntry {
                        position: [i as f32, 0.0],
                        velocity: [1.0, 0.0],
                        neighbors: None,
                    },
                )
            })
            .collect();
        w.insert_resource(AiObserveSnapshotSource::new(
            72,
            [0xab; 32],
            (1..=n).map(|i| (i, a.clone())).collect(),
            crowd,
        ));
        w
    }
    #[test]
    fn channels_filter_before_limit_and_preserve_tick() {
        use AiObserveMode::*;
        let w = fixture(20);
        for (mode, id_key, key) in [
            (Summary, "agent_id", "decision"),
            (Decision, "agent_id", "action_id"),
            (Spatial, "agent_id", "flow"),
            (Htn, "agent_id", "expansions"),
            (Crowd, "unit_id", "velocity"),
        ] {
            let r = sample(&w, mode, Some(20), Some(1), None);
            assert_eq!(r.data["status"], "live");
            assert_eq!(r.data["items"][0][id_key], 20);
            assert!(!r.data["items"][0][key].is_null());
            assert_eq!(r.data["tick"], 72);
            assert_eq!(r.data["digest"], "ab".repeat(32));
            assert_eq!(r.data["total_agents"], 20);
            assert_eq!(r.data["total_crowd_units"], 20);
            assert_eq!(r.data["matched_agents"], 1);
            assert_eq!(r.data["ledger_pressure_events"], 0);
            assert!(!r.truncated);
            let r = sample(&w, mode, None, Some(2), None);
            assert_eq!(r.data["items"].as_array().unwrap().len(), 2);
            assert!(r.truncated);
        }
    }
    #[test]
    fn absent_source_returns_empty_without_installing_resources() {
        let w = World::new();
        let r = sample(&w, AiObserveMode::Summary, None, None, None);
        assert_eq!(r.total_items, 0);
        assert!(!w.contains_resource::<AiObserveSnapshotSource>());
    }
    #[test]
    fn large_snapshot_respects_wire_budget_and_remains_read_only() {
        let w = fixture(50_000);
        for (requested, cap) in [(None, 4096), (Some(1000), 1000), (Some(u32::MAX), 16384)] {
            let r = sample(
                &w,
                AiObserveMode::Decision,
                None,
                Some(usize::MAX),
                requested,
            );
            assert_eq!(r.total_items, 50_000);
            assert!(r.truncated);
            assert_eq!(r.data["truncated"], true);
            assert_eq!(r.data["items"][0]["agent_id"], 1);
            assert_eq!(
                r,
                sample(&w, AiObserveMode::Decision, None, None, requested)
            );
            assert!(
                serde_json::to_vec(&SessionRpcResponse::Observe(r))
                    .unwrap()
                    .len()
                    <= cap
            );
        }
    }
    #[test]
    fn wire_contract_preserves_channels_null_scores_namespaces_and_statuses() {
        let mut world = World::new();
        let mut agents = std::collections::BTreeMap::new();
        agents.insert(
            7,
            AiAgentObservation {
                decisions: vec![
                    AiDecisionEntry {
                        channel: 3,
                        score: None,
                        ..Default::default()
                    },
                    AiDecisionEntry {
                        channel: 1,
                        score: Some(0.25),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
        );
        let mut crowd = std::collections::BTreeMap::new();
        crowd.insert(7, AiCrowdEntry::default());
        let source = AiObserveSnapshotSource::new(9, [0; 32], agents, crowd);
        world.insert_resource(source);
        let decision = sample(&world, AiObserveMode::Decision, Some(7), None, None);
        assert_eq!(decision.data["items"][0]["channel"], 1);
        assert_eq!(decision.data["items"][0]["score"], 0.25);
        assert_eq!(decision.data["items"][1]["channel"], 3);
        assert_eq!(decision.data["items"][1].get("score"), Some(&Value::Null));
        assert!(decision.data["items"][1].get("unit_id").is_none());
        let crowd_response = sample(&world, AiObserveMode::Crowd, Some(7), None, None);
        assert_eq!(crowd_response.data["items"][0]["unit_id"], 7);
        assert!(crowd_response.data["items"][0].get("agent_id").is_none());
        for (expected, status) in [
            ("uninitialized", AiObserveSnapshotSource::default()),
            ("faulted", AiObserveSnapshotSource::faulted(10, [0; 32])),
        ] {
            world.insert_resource(status);
            let response = sample(&world, AiObserveMode::Summary, None, None, None);
            assert_eq!(response.data["status"], expected);
            assert_eq!(response.data["items"], json!([]));
        }
    }
}
