use crate::*;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Boundary {
    exits: Vec<usize>,
    entries: Vec<usize>,
    points: Vec<usize>,
}

/// Sparse boundaries and stable window order. Long idle spans cost no storage.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Timeline {
    ticks: BTreeMap<u32, Boundary>,
    ranks: Arc<BTreeMap<WindowId, usize>>,
    indices: Vec<usize>,
    cancels: BTreeMap<AbilityId, Vec<(ActionTick, ActionTick)>>,
}
impl Timeline {
    pub fn compile(spec: &AbilitySpec) -> Self {
        Self::index(spec, None)
    }
    fn index(spec: &AbilitySpec, range: Option<std::ops::Range<u32>>) -> Self {
        let mut result = Self::default();
        let mut ranks = BTreeMap::new();
        let mut windows: Vec<_> = spec
            .windows
            .iter()
            .enumerate()
            .filter(|(_, w)| {
                range
                    .as_ref()
                    .is_none_or(|r| w.start.0 < r.end && w.end.0 >= r.start)
            })
            .collect();
        windows.sort_unstable_by_key(|(_, w)| (w.ordinal, &w.id));
        for (rank, (i, w)) in windows.into_iter().enumerate() {
            ranks.insert(w.id.clone(), rank);
            result.indices.push(i);
            if range.is_none()
                && let WindowKind::Cancel { abilities } = &w.kind
            {
                for target in abilities {
                    result
                        .cancels
                        .entry(target.clone())
                        .or_default()
                        .push((w.start, w.end));
                }
            }
            result
                .ticks
                .entry(w.start.0)
                .or_default()
                .entries
                .push(rank);
            result.ticks.entry(w.end.0).or_default().exits.push(rank);
        }
        // Prefix maxima handle nested and overlapping cancel intervals. A transition
        // can query the next cursor before that tick's window entries are processed.
        for spans in result.cancels.values_mut() {
            spans.sort_unstable();
            let mut latest = ActionTick(0);
            for (_, end) in spans {
                latest = latest.max(*end);
                *end = latest;
            }
        }
        result.ranks = Arc::new(ranks);
        for (i, p) in spec.events.iter().enumerate() {
            if range.as_ref().is_some_and(|r| !r.contains(&p.tick.0)) {
                continue;
            }
            result.ticks.entry(p.tick.0).or_default().points.push(i);
        }
        for b in result.ticks.values_mut() {
            b.points.sort_unstable_by_key(|&i| spec.events[i].ordinal);
        }
        result
    }
    pub(super) fn can_cancel(&self, target: &AbilityId, tick: ActionTick) -> bool {
        self.cancels.get(target).is_some_and(|spans| {
            let n = spans.partition_point(|&(start, _)| start <= tick);
            n > 0 && tick < spans[n - 1].1
        })
    }
    // A loaded or manually constructed set contains just the authoritative IDs.
    fn bind(&self, active: &mut ActiveWindows) -> Result<(), GameplayError> {
        if !std::ptr::eq(active.catalog_ranks.as_ptr(), Arc::as_ptr(&self.ranks)) {
            let ranks = active
                .ids
                .iter()
                .map(|id| self.rank(id))
                .collect::<Result<_, _>>()?;
            active.order = Arc::new(ranks);
            active.catalog_ranks = Arc::downgrade(&self.ranks);
        }
        Ok(())
    }
    fn rank(&self, id: &WindowId) -> Result<usize, GameplayError> {
        self.ranks
            .get(id)
            .copied()
            .ok_or(GameplayError::InvalidState)
    }
    pub(super) fn window<'a>(
        &self,
        spec: &'a AbilitySpec,
        id: &WindowId,
    ) -> Result<&'a ActionWindow, GameplayError> {
        Ok(&spec.windows[self.indices[self.rank(id)?]])
    }
    fn active<'a>(
        &self,
        spec: &'a AbilitySpec,
        a: &ActiveAttack,
    ) -> impl ExactSizeIterator<Item = &'a ActionWindow> {
        a.active_windows
            .order
            .iter()
            .map(|&rank| &spec.windows[self.indices[rank]])
    }
    pub(super) fn final_windows<'a>(
        &self,
        spec: &'a AbilitySpec,
    ) -> impl Iterator<Item = &'a ActionWindow> {
        self.ticks
            .get(&spec.duration.0)
            .into_iter()
            .flat_map(|b| &b.exits)
            .map(move |&rank| &spec.windows[self.indices[rank]])
    }
}

fn validate(ability: &AbilitySpec) -> Result<(), GameplayError> {
    let mut windows = BTreeSet::new();
    let mut points = BTreeSet::new();
    // Standalone specs bypass catalog admission. Every sample clones its window ID.
    for w in &ability.windows {
        bound(
            "identifier bytes",
            w.id.as_str().len(),
            GameplayLimits::MAX.max_id_bytes,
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
    if attack.ability_id != ability.id || attack.cursor > ability.duration {
        return Err(GameplayError::InvalidState);
    }
    let from = attack.cursor.0;
    let end = from.saturating_add(ticks.0).min(ability.duration.0);
    let interval = from..end;
    // Admit output before allocating rank, validation or event storage.
    let mut count = ability
        .events
        .iter()
        .filter(|p| interval.contains(&p.tick.0))
        .count();
    for w in &ability.windows {
        let samples = end.min(w.end.0).saturating_sub(from.max(w.start.0));
        count = count
            .saturating_add(samples as usize)
            .saturating_add(usize::from(interval.contains(&w.start.0)))
            .saturating_add(usize::from(
                interval.contains(&w.end.0)
                    || (from < end && end == ability.duration.0 && w.end.0 == end),
            ));
    }
    bound("timeline events", count, MAX_TIMELINE_EVENTS)?;
    validate(ability)?;
    if from == end {
        return Ok(Vec::new());
    }
    let timeline = Timeline::index(ability, Some(interval));
    let mut branch = attack.clone();
    // A standalone caller may seek to a cursor without supplying derived membership.
    branch.active_windows = ActiveWindows::default();
    branch.active_windows.ids = ability
        .windows
        .iter()
        .filter(|w| w.start < branch.cursor && branch.cursor <= w.end)
        .map(|w| w.id.clone())
        .collect();
    let events = advance_validated(
        ability,
        &timeline,
        &mut branch,
        ticks,
        |event, _| event,
        |_| Ok(()),
    )?;
    debug_assert_eq!(events.len(), count);
    *attack = branch;
    Ok(events)
}

// The simulation keeps the source point alongside each event for direct dispatch.
fn advance_validated<'a, T>(
    ability: &'a AbilitySpec,
    timeline: &Timeline,
    attack: &mut ActiveAttack,
    ticks: TickSpan,
    emit: impl Fn(GameplayEvent, Option<&'a PointEvent>) -> T,
    mut project: impl FnMut(&'a ActionWindow) -> Result<(), GameplayError>,
) -> Result<Vec<T>, GameplayError> {
    if attack.ability_id != ability.id || attack.cursor > ability.duration {
        return Err(GameplayError::InvalidState);
    }
    let from = attack.cursor.0;
    let end = from.saturating_add(ticks.0).min(ability.duration.0);
    if from == end {
        return Ok(Vec::new());
    }
    timeline.bind(&mut attack.active_windows)?;
    // Count sparse spans before materializing any samples, including the final exit.
    let mut count = 0usize;
    let mut open = attack.active_windows.len();
    let mut cursor = from;
    for (&tick, b) in timeline.ticks.range(from..end) {
        count = count.saturating_add(open.saturating_mul((tick - cursor) as usize));
        count = count.saturating_add(b.exits.len() + b.entries.len() + b.points.len());
        open = open
            .checked_sub(b.exits.len())
            .ok_or(GameplayError::InvalidState)?
            + b.entries.len();
        cursor = tick;
    }
    count = count.saturating_add(open.saturating_mul((end - cursor) as usize));
    if end == ability.duration.0 {
        count = count.saturating_add(open);
    }
    bound("timeline events", count, MAX_TIMELINE_EVENTS)?;
    let id = attack.id;
    let mut events = Vec::new();
    events
        .try_reserve(count)
        .map_err(|_| GameplayError::Overflow)?;
    let mut tick = from;
    while tick < end {
        if let Some(b) = timeline.ticks.get(&tick) {
            for &i in &b.exits {
                let w = &ability.windows[timeline.indices[i]];
                attack.active_windows.exit(&w.id, i);
                events.push(emit(GameplayEvent::WindowExited(id, w.id.clone()), None));
            }
            for &i in &b.entries {
                let w = &ability.windows[timeline.indices[i]];
                attack.active_windows.enter(w.id.clone(), i);
                events.push(emit(GameplayEvent::WindowEntered(id, w.id.clone()), None));
            }
            for &i in &b.points {
                let point = &ability.events[i];
                events.push(emit(GameplayEvent::Point(id, point.ordinal), Some(point)));
            }
        }
        let next = timeline
            .ticks
            .range(tick + 1..end)
            .next()
            .map_or(end, |(&t, _)| t);
        if !attack.active_windows.is_empty() {
            for _ in tick..next {
                for w in timeline.active(ability, attack) {
                    events.push(emit(GameplayEvent::WindowSample(id, w.id.clone()), None));
                    project(w)?;
                }
            }
        }
        tick = next;
    }
    if end == ability.duration.0
        && let Some(b) = timeline.ticks.get(&end)
    {
        for &i in &b.exits {
            let w = &ability.windows[timeline.indices[i]];
            attack.active_windows.exit(&w.id, i);
            events.push(emit(GameplayEvent::WindowExited(id, w.id.clone()), None));
        }
    }
    debug_assert_eq!(events.len(), count);
    attack.cursor = ActionTick(end);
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
            let timeline = catalog.timeline(&attack.ability_id)?;
            let origin = origins.get(&key).copied().unwrap_or_default();
            let mut defense = (combat.invuln, combat.super_armor);
            let mut project = |w: &'a ActionWindow| {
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
                    WindowKind::Invuln => defense.0 = true,
                    WindowKind::SuperArmor => defense.1 = true,
                    _ => (),
                }
                Ok(())
            };
            let events = if frozen {
                timeline.bind(&mut attack.active_windows)?;
                for w in timeline.active(spec, attack) {
                    project(w)?;
                }
                Vec::new()
            } else {
                advance_validated(
                    spec,
                    timeline,
                    attack,
                    TickSpan(1),
                    |event, point| (event, point),
                    project,
                )?
            };
            frame.defenses.insert(key, defense);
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
        let Some(mut attack) = self.actor_mut(actor)?.combat.active_attack.take() else {
            return Ok(None);
        };
        let spec = self
            .catalog
            .ability(&attack.ability_id)
            .ok_or(GameplayError::InvalidState)?;
        let timeline = self.catalog.timeline(&attack.ability_id)?;
        timeline.bind(&mut attack.active_windows)?;
        let exits = timeline.active(spec, &attack);
        self.charge(exits.len())?;
        self.output
            .events
            .extend(exits.map(|w| GameplayEvent::WindowExited(attack.id, w.id.clone())));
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
    fn standalone_sampling_checks_binding_before_resolving_any_defense() {
        let mut catalog = sample_catalog_asset();
        let mut state = sample_gameplay_state();
        let attack = new_attack(&catalog.abilities[0]);
        let actor = attack.id.actor;
        state.actors.get_mut(&actor).unwrap().combat.active_attack = Some(attack);
        catalog.spec.abilities.clear();
        catalog.digest.0[0] ^= 1;
        assert_eq!(
            super::super::hits::sample_hits(&catalog, &state, &CombatFrame::default()),
            Err(GameplayError::CatalogMismatch {
                expected: catalog.digest(),
                actual: state.binding.catalog_digest
            })
        );
    }

    #[test]
    fn standalone_interval_does_not_index_cancel_targets_or_distant_boundaries() {
        let mut spec = sample_catalog_spec().abilities.remove(0);
        spec.windows[0].kind = WindowKind::Cancel {
            abilities: vec!["next".into(); 4096],
        };
        spec.events.clear();
        let idle = Timeline::index(&spec, Some(0..1));
        assert!(idle.ticks.is_empty());
        assert!(idle.cancels.is_empty());
        let mut attack = new_attack(&spec);
        assert!(advance(&spec, &mut attack, TickSpan(1)).unwrap().is_empty());
        spec.windows[0].end = spec.duration;
        let events = advance(&spec, &mut attack, TickSpan(u32::MAX)).unwrap();
        assert!(matches!(
            events.last(),
            Some(GameplayEvent::WindowExited(_, _))
        ));
        assert_eq!(events.len(), spec.duration.0 as usize + 1);
    }

    #[test]
    fn cancellation_uses_the_next_cursor_and_keeps_the_outer_interval() {
        let mut spec = sample_catalog_spec().abilities.remove(0);
        let next = AbilityId::from("follow");
        spec.windows = [(3, 4), (1, 5)]
            .into_iter()
            .map(|(start, end)| ActionWindow {
                id: WindowId(format!("cancel-{start}")),
                ordinal: start,
                start: ActionTick(start),
                end: ActionTick(end),
                kind: WindowKind::Cancel {
                    abilities: vec![next.clone()],
                },
            })
            .collect();
        let timeline = Timeline::compile(&spec);
        for tick in 0..=5 {
            assert_eq!(
                timeline.can_cancel(&next, ActionTick(tick)),
                (1..5).contains(&tick)
            );
            assert!(!timeline.can_cancel(&spec.id, ActionTick(tick)));
        }
    }

    #[test]
    fn frozen_and_final_samples_keep_defense_and_ordinal_order() {
        let mut catalog = sample_catalog_asset();
        let mut state = sample_gameplay_state();
        let mut actors = state.actors.keys().copied();
        let target = actors.next().unwrap();
        let source = actors.next().unwrap();
        let spec = &mut catalog.spec.abilities[0];
        let WindowKind::Hitbox(hit) = &spec.windows[0].kind else {
            panic!()
        };
        let damage = hit.damage.clone();
        spec.duration = ActionTick(3);
        spec.windows = [
            ("armor", 8, WindowKind::SuperArmor),
            ("shield", 1, WindowKind::Invuln),
        ]
        .into_iter()
        .map(|(id, ordinal, kind)| ActionWindow {
            id: id.into(),
            ordinal,
            kind,
            start: ActionTick(0),
            end: ActionTick(3),
        })
        .collect();
        catalog.recompile();
        let mut input = GameplayTickInput::default();
        input.combat.contacts.push(HitContactProjection {
            key: HitKey {
                attack: AttackId {
                    source: AttackSource::External,
                    actor: source,
                    activation_serial: 1,
                },
                group: HitGroupId(1),
                pulse: 0,
                target,
            },
            damage,
        });
        input
            .commands
            .push(GameplayCommand::Transition(TransitionRequest {
                actor: target,
                ability_id: "strike".into(),
                input_token: None,
            }));
        let mut prior = None;
        for tick in 0..=4 {
            input.sim_tick = SimTick(tick);
            let output = step_tick(&catalog, &mut state, &input).unwrap();
            input.commands.clear();
            let samples: Vec<_> = output
                .events
                .iter()
                .filter_map(|event| match event {
                    GameplayEvent::WindowSample(_, id) => Some(id.as_str()),
                    _ => None,
                })
                .collect();
            if tick == 4 {
                assert_eq!(output.hits.hits.len(), 1);
                break;
            }
            assert!(output.hits.hits.is_empty());
            if tick == 1 {
                assert!(samples.is_empty());
            } else {
                assert_eq!(samples, ["shield", "armor"]);
            }
            let attack = state.actors[&target].combat.active_attack.as_ref();
            if tick == 3 {
                assert!(attack.is_none());
                continue;
            }
            let order = &attack.unwrap().active_windows.order;
            if let Some(index) = &prior {
                assert!(Arc::ptr_eq(index, order));
            }
            if tick == 0 {
                state.actors.get_mut(&target).unwrap().clock.pending_freeze = TickSpan(1);
                #[cfg(feature = "rollback")]
                {
                    let bytes = export_portable(&state, &catalog).unwrap();
                    state = import_portable(&bytes, &catalog).unwrap();
                }
            } else {
                prior = Some(order.clone());
            }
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
        catalog.recompile();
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
        catalog.recompile();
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
