use crate::*;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default)]
struct Boundary<'a> {
    exits: Vec<&'a ActionWindow>,
    entries: Vec<&'a ActionWindow>,
    points: Vec<&'a PointEvent>,
}

fn validate(ability: &AbilitySpec) -> Result<(), GameplayError> {
    let mut windows = BTreeSet::new();
    let mut points = BTreeSet::new();
    // Standalone specs bypass catalog admission. Every sample clones its window ID.
    for w in &ability.windows {
        sim::limit(
            "identifier bytes",
            GameplayLimits::MAX.max_id_bytes,
            w.id.as_str().len(),
        )?;
        if w.start >= w.end || w.end > ability.duration || !windows.insert(&w.id) {
            return Err(GameplayError::InvalidRange);
        }
    }
    if ability.duration.0 == 0
        || ability
            .events
            .iter()
            .any(|p| p.tick >= ability.duration || !points.insert((p.tick, p.ordinal)))
    {
        return Err(GameplayError::InvalidRange);
    }
    Ok(())
}

// A standalone call may span many simulation ticks. Bound its materialized output
// independently of both the catalog record count and the per-tick mutation limit.
const MAX_TIMELINE_EVENTS: usize = 131_072;

/// Advances at most 131,072 events per call. Split larger spans across calls.
pub fn advance(
    ability: &AbilitySpec,
    attack: &mut ActiveAttack,
    ticks: TickSpan,
) -> Result<Vec<GameplayEvent>, GameplayError> {
    if ticks.0 == 0 {
        return Ok(Vec::new());
    }
    validate(ability)?;
    advance_validated(ability, attack, ticks, |event, _| event)
}

// The simulation keeps the source point alongside each event for direct dispatch.
fn advance_validated<'a, T>(
    ability: &'a AbilitySpec,
    attack: &mut ActiveAttack,
    ticks: TickSpan,
    emit: impl Fn(GameplayEvent, Option<&'a PointEvent>) -> T,
) -> Result<Vec<T>, GameplayError> {
    if attack.ability_id != ability.id || attack.cursor > ability.duration {
        return Err(GameplayError::InvalidState);
    }
    let from = attack.cursor.0;
    let end = from.saturating_add(ticks.0).min(ability.duration.0);
    if from == end {
        return Ok(Vec::new());
    }
    // Sweep boundaries in order. Only occupied intervals need per-tick work.
    let mut boundaries = BTreeMap::<u32, Boundary<'_>>::new();
    boundaries.entry(from).or_default();
    boundaries.entry(end).or_default();
    let mut open = BTreeSet::new();
    let mut count = 0usize;
    for w in &ability.windows {
        let (start, stop) = (w.start.0, w.end.0);
        if start < from && stop >= from {
            open.insert((w.ordinal, &w.id));
        }
        if (from..end).contains(&stop) || (stop == end && end == ability.duration.0) {
            boundaries.entry(stop).or_default().exits.push(w);
            count = count.saturating_add(1);
        }
        if (from..end).contains(&start) {
            boundaries.entry(start).or_default().entries.push(w);
            count = count.saturating_add(1);
        }
        count = count.saturating_add((start.max(from)..stop.min(end)).len());
    }
    for p in &ability.events {
        if (from..end).contains(&p.tick.0) {
            boundaries.entry(p.tick.0).or_default().points.push(p);
            count = count.saturating_add(1);
        }
    }
    sim::limit("timeline events", MAX_TIMELINE_EVENTS, count)?;
    let id = attack.id;
    let mut events = Vec::new();
    events
        .try_reserve(count)
        .map_err(|_| GameplayError::Overflow)?;
    let mut boundaries = boundaries.into_iter().peekable();
    while let Some((tick, mut boundary)) = boundaries.next() {
        boundary.exits.sort_unstable_by_key(|w| (w.ordinal, &w.id));
        boundary
            .entries
            .sort_unstable_by_key(|w| (w.ordinal, &w.id));
        boundary.points.sort_unstable_by_key(|point| point.ordinal);
        for w in boundary.exits {
            open.remove(&(w.ordinal, &w.id));
            events.push(emit(GameplayEvent::WindowExited(id, w.id.clone()), None));
        }
        for w in boundary.entries {
            open.insert((w.ordinal, &w.id));
            events.push(emit(GameplayEvent::WindowEntered(id, w.id.clone()), None));
        }
        events.extend(
            boundary
                .points
                .into_iter()
                .map(|point| emit(GameplayEvent::Point(id, point.ordinal), Some(point))),
        );
        if !open.is_empty()
            && let Some((next, _)) = boundaries.peek()
        {
            for _ in tick..*next {
                events.extend(open.iter().map(|&(_, window)| {
                    emit(GameplayEvent::WindowSample(id, window.clone()), None)
                }));
            }
        }
    }
    debug_assert_eq!(events.len(), count);
    attack.cursor = ActionTick(end);
    attack.active_windows = open.into_iter().map(|(_, id)| id.clone()).collect();
    Ok(events)
}

impl<'a> sim::Draft<'a> {
    pub(crate) fn timeline(
        &mut self,
        frame: &mut super::hits::Projections<'a>,
    ) -> Result<(), GameplayError> {
        let origins: BTreeMap<_, _> = frame.origins.iter().copied().collect();
        if origins.len() != frame.origins.len() {
            return Err(GameplayError::InvalidState);
        }
        for key in origins.keys() {
            if !self.state.actors.contains_key(key) {
                return Err(GameplayError::UnknownActor(*key));
            }
        }
        let active: Vec<_> = self
            .state
            .actors
            .iter()
            .filter_map(|(&key, a)| a.combat.active_attack.as_ref().map(|_| key))
            .collect();
        for key in active {
            let frozen = self.frozen.contains(&key);
            let catalog = self.catalog;
            let combat = &mut self.actor_mut(key)?.combat;
            let attack = combat
                .active_attack
                .as_mut()
                .ok_or(GameplayError::InvalidState)?;
            let spec = catalog
                .ability(&attack.ability_id)
                .ok_or(GameplayError::InvalidState)?;
            let id = attack.id;
            let tick = attack.cursor;
            let events = if frozen {
                Vec::new()
            } else {
                advance_validated(spec, attack, TickSpan(1), |event, point| (event, point))?
            };
            let origin = origins.get(&key).copied().unwrap_or_default();
            for w in &spec.windows {
                let sampled = if frozen {
                    attack.active_windows.contains(&w.id)
                } else {
                    w.start <= tick && tick < w.end
                };
                if !sampled {
                    continue;
                }
                match &w.kind {
                    WindowKind::Hitbox(h) if !frozen => frame.hitboxes.push(super::hits::Strike {
                        attack: id,
                        group: h.group,
                        pulse: h
                            .pulse_interval
                            .map_or(0, |n| (tick.0 - w.start.0) / n.get()),
                        shape: h.shape.translated(origin)?,
                        mask: h.mask,
                        damage: &h.damage,
                    }),
                    WindowKind::Hurtbox(h) => frame.hurtboxes.push(HurtboxProjection {
                        actor: key,
                        shape: h.shape.translated(origin)?,
                        mask: h.mask,
                    }),
                    _ => (),
                }
            }
            self.charge(events.len())?;
            for (event, point) in events {
                self.output.events.push(event);
                if let Some(point) = point {
                    let ordinal = point.ordinal;
                    let sim_tick = self.state.sim_tick;
                    match &point.kind {
                        PointEventKind::Present(cue) => {
                            self.output.presentation.push(PresentationIntent {
                                sim_tick,
                                actor: key,
                                ordinal,
                                cue: cue.clone(),
                            })
                        }
                        PointEventKind::Settle(effect_id) => {
                            self.output.settled.push(PendingSettledEffect {
                                sim_tick,
                                actor: key,
                                ordinal,
                                effect_id: effect_id.clone(),
                                payload: Vec::new(),
                            })
                        }
                        PointEventKind::ApplyEffect(effect) => {
                            self.apply(key, key, effect, 1)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn end_attack(
        &mut self,
        actor: ActorKey,
    ) -> Result<Option<AttackId>, GameplayError> {
        let Some(attack) = self.actor_mut(actor)?.combat.active_attack.take() else {
            return Ok(None);
        };
        let spec = self
            .catalog
            .ability(&attack.ability_id)
            .ok_or(GameplayError::InvalidState)?;
        let mut exits: Vec<_> = spec
            .windows
            .iter()
            .filter(|w| attack.active_windows.contains(&w.id))
            .collect();
        exits.sort_unstable_by_key(|w| (w.ordinal, &w.id));
        self.charge(exits.len())?;
        self.output.events.extend(
            exits
                .into_iter()
                .map(|w| GameplayEvent::WindowExited(attack.id, w.id.clone())),
        );
        self.actor_mut(actor)?
            .combat
            .consumed_hits
            .retain(|h| h.attack != attack.id);
        Ok(Some(attack.id))
    }

    pub(crate) fn finish_attacks(&mut self) -> Result<(), GameplayError> {
        let mut ended = Vec::new();
        for actor in self.state.actors.values() {
            if let Some(a) = &actor.combat.active_attack
                && a.cursor
                    == self
                        .catalog
                        .ability(&a.ability_id)
                        .ok_or(GameplayError::InvalidState)?
                        .duration
            {
                ended.push(actor.key);
            }
        }
        for key in ended {
            self.end_attack(key)?;
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use fixture::*;

    fn new_attack(spec: &AbilitySpec) -> ActiveAttack {
        let actor = *sample_gameplay_state().actors.keys().next().unwrap();
        ActiveAttack {
            id: AttackId {
                source: AttackSource::Local,
                actor,
                activation_serial: 1,
            },
            ability_id: spec.id.clone(),
            cursor: ActionTick(0),
            active_windows: Default::default(),
        }
    }

    #[test]
    fn standalone_samples_cannot_amplify_an_oversized_window_id() {
        let mut spec = sample_catalog_spec().abilities.remove(0);
        spec.windows[0].id = WindowId("x".repeat(GameplayLimits::MAX.max_id_bytes + 1));
        let mut attack = new_attack(&spec);
        assert!(matches!(
            advance(&spec, &mut attack, TickSpan(2)),
            Err(GameplayError::LimitExceeded {
                budget: "identifier bytes",
                ..
            })
        ));
        assert_eq!(attack.cursor, ActionTick(0));
    }

    #[test]
    fn large_spans_count_all_event_kinds_before_expansion_without_advancing() {
        let mut spec = sample_catalog_spec().abilities.remove(0);
        let mut attack = new_attack(&spec);
        let before = attack.clone();
        // Samples cover [1, duration). The entry, point and final exit add three.
        for duration in [MAX_TIMELINE_EVENTS as u32 - 1, u32::MAX] {
            spec.duration = ActionTick(duration);
            spec.windows[0].end = spec.duration;
            assert_eq!(
                advance(&spec, &mut attack, TickSpan(u32::MAX)),
                Err(GameplayError::LimitExceeded {
                    budget: "timeline events",
                    limit: MAX_TIMELINE_EVENTS,
                    actual: (duration as usize).saturating_add(2),
                })
            );
            assert_eq!(attack, before);
        }
    }

    #[test]
    fn unsorted_catalog_points_dispatch_in_ordinal_order_with_their_own_payloads() {
        let mut catalog = sample_catalog_asset();
        let mut state = sample_gameplay_state();
        let actor = *state.actors.keys().next().unwrap();
        catalog.spec.abilities[0].events = (1..=2048)
            .rev()
            .map(|ordinal| PointEvent {
                tick: ActionTick(0),
                ordinal,
                kind: PointEventKind::Present(CueId(format!("cue-{ordinal}"))),
            })
            .collect();
        let input = GameplayTickInput {
            commands: vec![GameplayCommand::Transition(TransitionRequest {
                actor,
                ability_id: "strike".into(),
                input_token: None,
            })],
            ..Default::default()
        };
        let output = step_tick(&catalog, &mut state, &input).unwrap();
        assert_eq!(output.presentation.len(), 2048);
        for (ordinal, intent) in (1..).zip(output.presentation) {
            assert_eq!(intent.ordinal, ordinal);
            assert_eq!(intent.cue, CueId(format!("cue-{ordinal}")));
        }
    }

    #[test]
    fn long_window_and_sparse_tail_have_no_catalog_record_limit() {
        let mut spec = sample_catalog_spec().abilities.remove(0);
        spec.duration = ActionTick(u32::MAX);
        spec.windows[0].end = ActionTick(65539);
        let mut attack = new_attack(&spec);
        let events = advance(&spec, &mut attack, TickSpan(u32::MAX)).unwrap();
        assert_eq!(events.len(), 65538 + 3);
        assert_eq!(attack.cursor, spec.duration);
        assert!(attack.active_windows.is_empty());
    }

    #[test]
    fn settled_work_belongs_to_the_committed_branch_and_is_never_delivered_twice() {
        let mut catalog = sample_catalog_asset();
        let mut state = sample_gameplay_state();
        let actor = *state.actors.keys().next().unwrap();
        catalog.spec.abilities[0].events.push(PointEvent {
            tick: ActionTick(0),
            ordinal: 2,
            kind: PointEventKind::Settle("unlock".into()),
        });
        let input = GameplayTickInput {
            commands: vec![GameplayCommand::Transition(TransitionRequest {
                actor,
                ability_id: "strike".into(),
                input_token: None,
            })],
            ..Default::default()
        };
        let plan = plan_tick(&catalog, &state, &input).unwrap();
        assert!(state.pending_settled_effects.is_empty());
        assert_eq!(plan.output().settled.len(), 1);
        let output = commit_tick(&mut state, plan.clone()).unwrap();
        assert_eq!(state.pending_settled_effects, output.settled);
        assert_eq!(
            commit_tick(&mut state, plan),
            Err(GameplayError::StaleRevision)
        );
        let next = step_tick(
            &catalog,
            &mut state,
            &GameplayTickInput {
                sim_tick: SimTick(1),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(next.settled.is_empty());
        assert_eq!(next.presentation.len(), 1);
        assert_eq!(state.pending_settled_effects, output.settled);
    }
}
