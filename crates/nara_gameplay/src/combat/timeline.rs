use crate::*;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default)]
struct Boundary<'a> {
    exits: Vec<&'a ActionWindow>,
    entries: Vec<&'a ActionWindow>,
    points: Vec<u32>,
}

pub(super) fn validate(ability: &AbilitySpec) -> Result<(), GameplayError> {
    let mut windows = BTreeSet::new();
    let mut points = BTreeSet::new();
    if ability.duration.0 == 0
        || ability
            .windows
            .iter()
            .any(|w| w.start >= w.end || w.end > ability.duration || !windows.insert(&w.id))
        || ability
            .events
            .iter()
            .any(|p| p.tick >= ability.duration || !points.insert((p.tick, p.ordinal)))
    {
        return Err(GameplayError::InvalidRange);
    }
    Ok(())
}

pub fn advance(
    ability: &AbilitySpec,
    attack: &mut ActiveAttack,
    ticks: TickSpan,
) -> Result<Vec<GameplayEvent>, GameplayError> {
    if ticks.0 == 0 {
        return Ok(Vec::new());
    }
    validate(ability)?;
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
        }
        if (from..end).contains(&start) {
            boundaries.entry(start).or_default().entries.push(w);
        }
        count = count
            .checked_add((start.max(from)..stop.min(end)).len())
            .ok_or(GameplayError::Overflow)?;
    }
    for p in &ability.events {
        if (from..end).contains(&p.tick.0) {
            boundaries
                .entry(p.tick.0)
                .or_default()
                .points
                .push(p.ordinal);
        }
    }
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
        boundary.points.sort_unstable();
        for w in boundary.exits {
            open.remove(&(w.ordinal, &w.id));
            events.push(GameplayEvent::WindowExited(id, w.id.clone()));
        }
        for w in boundary.entries {
            open.insert((w.ordinal, &w.id));
            events.push(GameplayEvent::WindowEntered(id, w.id.clone()));
        }
        events.extend(
            boundary
                .points
                .into_iter()
                .map(|ordinal| GameplayEvent::Point(id, ordinal)),
        );
        if !open.is_empty()
            && let Some((next, _)) = boundaries.peek()
        {
            for _ in tick..*next {
                events.extend(
                    open.iter()
                        .map(|&(_, window)| GameplayEvent::WindowSample(id, window.clone())),
                );
            }
        }
    }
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
                advance(spec, attack, TickSpan(1))?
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
            for event in events {
                let ordinal = match &event {
                    GameplayEvent::Point(_, ordinal) => Some(*ordinal),
                    _ => None,
                };
                self.output.events.push(event);
                if let Some(ordinal) = ordinal {
                    let point = spec
                        .events
                        .iter()
                        .find(|p| p.tick == tick && p.ordinal == ordinal)
                        .ok_or(GameplayError::InvalidState)?;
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
    #[test]
    fn long_window_and_sparse_tail_have_no_catalog_record_limit() {
        let mut spec = sample_catalog_spec().abilities.remove(0);
        spec.duration = ActionTick(u32::MAX);
        spec.windows[0].end = ActionTick(65539);
        let actor = *sample_gameplay_state().actors.keys().next().unwrap();
        let mut attack = ActiveAttack {
            id: AttackId {
                source: AttackSource::Local,
                actor,
                activation_serial: 1,
            },
            ability_id: spec.id.clone(),
            cursor: ActionTick(0),
            active_windows: Default::default(),
        };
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
