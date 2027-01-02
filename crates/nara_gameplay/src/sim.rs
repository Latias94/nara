//! Simulate on a private branch and publish only a complete successful tick.
use crate::*;
use std::collections::BTreeSet;

pub(crate) fn bump(revision: &mut u64) -> Result<(), GameplayError> {
    *revision = revision.checked_add(1).ok_or(GameplayError::Overflow)?;
    Ok(())
}

#[derive(Default)]
struct MutationBudget(usize);
impl MutationBudget {
    fn check(&self, n: usize) -> Result<(), GameplayError> {
        bound(
            "mutations per tick",
            self.0.saturating_add(n),
            GameplayLimits::MAX.max_mutations_per_tick,
        )
    }
}

pub(crate) struct Draft<'a> {
    pub catalog: &'a GameplayCatalogAsset,
    pub state: GameplayState,
    pub output: GameplayTickOutput,
    pub frozen: BTreeSet<ActorKey>,
    mutations: MutationBudget,
}

impl<'a> Draft<'a> {
    pub fn new(
        catalog: &'a GameplayCatalogAsset,
        state: &GameplayState,
    ) -> Result<Self, GameplayError> {
        check_binding(&state.binding, catalog)?;
        let mut state = state.clone();
        attributes::restore_indices(&mut state, catalog)?;
        let sim_tick = state.sim_tick;
        Ok(Self {
            catalog,
            state,
            output: GameplayTickOutput {
                sim_tick,
                ..Default::default()
            },
            frozen: BTreeSet::new(),
            mutations: MutationBudget::default(),
        })
    }

    // Charge commands, transitions, events, hits, triggers, effect operations,
    // grants and attribute writes against one shared limit across all stages.
    pub fn charge(&mut self, n: usize) -> Result<(), GameplayError> {
        self.mutations.check(n)?;
        self.mutations.0 += n;
        Ok(())
    }
    pub(crate) fn remaining_mutations(&self) -> usize {
        GameplayLimits::MAX.max_mutations_per_tick - self.mutations.0
    }

    pub fn actor_mut(&mut self, actor: ActorKey) -> Result<&mut GameplayActor, GameplayError> {
        self.state
            .actors
            .get_mut(&actor)
            .ok_or(GameplayError::UnknownActor(actor))
    }
}
// One actor-local buffer horizon for the default tick entry point. Explicit
// ingestion accepts a game-selected horizon.
pub const DEFAULT_INPUT_TTL: NonZeroTickSpan = NonZeroTickSpan::new(6).unwrap();

impl Draft<'_> {
    fn clock(&mut self) -> Result<(), GameplayError> {
        for (&key, actor) in &mut self.state.actors {
            if key != actor.key
                || actor
                    .combat
                    .active_attack
                    .as_ref()
                    .is_some_and(|a| a.id.actor != key)
            {
                return Err(GameplayError::InvalidState);
            }
            bump(&mut actor.revision)?;
            if actor_clock::advance_clock(&mut actor.clock)? == ActorStep::Frozen {
                self.frozen.insert(key);
            }
        }
        Ok(())
    }

    fn expire(&mut self) -> Result<(), GameplayError> {
        self.state
            .interactions
            .cooldowns
            .retain(|_, until| *until > self.state.sim_tick);
        for actor in self.state.actors.values_mut() {
            actor
                .combat
                .cooldowns
                .retain(|_, until| *until > actor.clock.tick);
        }
        self.expire_effects()
    }

    fn spawn(&mut self, key: ActorKey) -> Result<(), GameplayError> {
        if self.state.actors.contains_key(&key) {
            return Err(GameplayError::InvalidState);
        }
        check_roster(
            self.state.actors.len() + 1,
            self.catalog,
            GameplayLimits::MAX,
        )?;
        let mut actor = GameplayActor::new(key, self.catalog);
        attributes::recompute(self.catalog, &mut actor)?;
        self.state.actors.insert(key, actor);
        self.output.events.push(GameplayEvent::Spawned(key));
        Ok(())
    }

    fn despawn(&mut self, key: ActorKey) -> Result<(), GameplayError> {
        self.state
            .actors
            .remove(&key)
            .ok_or(GameplayError::UnknownActor(key))?;
        self.frozen.remove(&key);
        let seats: Vec<_> = self
            .state
            .input
            .seat_bindings
            .iter()
            .filter_map(|(&seat, &actor)| (actor == key).then_some(seat))
            .collect();
        input_buffer::reset(&mut self.state, false, &seats);
        self.state
            .input
            .seat_bindings
            .retain(|_, actor| *actor != key);
        let interactions = &mut self.state.interactions;
        interactions
            .previous_inside
            .retain(|(actor, _), _| *actor != key);
        interactions.cooldowns.retain(|k, _| k.actor != Some(key));
        self.output.events.push(GameplayEvent::Despawned(key));
        Ok(())
    }

    fn commands<'a>(
        &mut self,
        commands: &'a [GameplayCommand],
    ) -> Result<Vec<&'a TransitionRequest>, GameplayError> {
        let mut requests = Vec::new();
        let catalog = self.catalog;
        for cmd in commands {
            match cmd {
                GameplayCommand::Spawn(key) => self.spawn(*key)?,
                GameplayCommand::Despawn(key) => self.despawn(*key)?,
                GameplayCommand::Grounded { actor, grounded } => {
                    let a = self.actor_mut(*actor)?;
                    a.coyote.observe_grounded(*grounded, a.clock.tick);
                }
                GameplayCommand::Grant { actor, tag, source } => {
                    tags::grant(catalog, &mut self.actor_mut(*actor)?.tags, *tag, *source)?
                }
                GameplayCommand::Revoke { actor, tag, source } => {
                    tags::revoke(catalog, &mut self.actor_mut(*actor)?.tags, *tag, *source)?
                }
                GameplayCommand::Modify { actor, delta } => self.modify(*actor, delta)?,
                GameplayCommand::ApplyEffect {
                    source,
                    target,
                    effect_id,
                } => {
                    if !self.state.actors.contains_key(source) {
                        return Err(GameplayError::UnknownActor(*source));
                    }
                    self.apply(*source, *target, effect_id, 0)?;
                }
                GameplayCommand::RemoveEffect { target, instance } => {
                    self.remove_effect(*target, *instance)?
                }
                GameplayCommand::Freeze { actor, ticks } => {
                    let clock = &mut self.actor_mut(*actor)?.clock;
                    clock.pending_freeze = clock.pending_freeze.max(*ticks);
                }
                GameplayCommand::Transition(request) => requests.push(request),
            }
        }
        Ok(requests)
    }

    fn resolve_interactions(
        &mut self,
        plan: InteractionPlan,
    ) -> Result<Vec<(ActorKey, InteractableTemplateId)>, GameplayError> {
        self.charge(plan.triggered.len())?;
        self.state.interactions = plan.next;
        self.output.prompts = plan.prompts;
        let mut reactions = Vec::new();
        for (actor, target, id) in plan.triggered {
            if let Some(&press) = plan.presses.get(&(actor, target)) {
                input_buffer::consume_at(&mut self.state.input, actor, press)?;
            }
            self.output
                .events
                .push(GameplayEvent::Interaction { actor, target });
            reactions.push((actor, id));
        }
        Ok(reactions)
    }

    fn reactions(
        &mut self,
        interactions: Vec<(ActorKey, InteractableTemplateId)>,
    ) -> Result<(), GameplayError> {
        let hits = std::mem::take(&mut self.output.hits);
        for hit in &hits.hits {
            let key = hit.key;
            for id in hit.effects.iter() {
                self.apply(key.attack.actor, key.target, id, 1)?;
            }
        }
        self.output.hits = hits;
        for (actor, id) in interactions {
            let spec = self
                .catalog
                .interactable(&id)
                .ok_or(GameplayError::InvalidState)?;
            for effect in &spec.effects {
                self.apply(actor, actor, effect, 1)?;
            }
        }
        self.finish_attacks()
    }
}

fn simulate_tick(
    catalog: &GameplayCatalogAsset,
    state: &GameplayState,
    input: &GameplayTickInput,
) -> Result<(GameplayState, GameplayTickOutput), GameplayError> {
    if state.sim_tick != input.sim_tick {
        return Err(GameplayError::TickMismatch {
            expected: state.sim_tick,
            actual: input.sim_tick,
        });
    }
    let limits = GameplayLimits::MAX;
    bound(
        "mutations per tick",
        input.commands.len(),
        limits.max_mutations_per_tick,
    )?;
    let mut draft = Draft::new(catalog, state)?;
    bump(&mut draft.state.revision)?;
    for count in [
        input.commands.len(),
        input.input.edges.len(),
        input.input.held.len(),
        input.input.seat_bindings.len(),
        input.input.reset_seats.len(),
    ] {
        draft.charge(count)?;
    }
    for count in [
        input.combat.origins.len(),
        input.combat.hitboxes.len(),
        input.combat.hurtboxes.len(),
        input.combat.contacts.len(),
    ] {
        bound("frame records", count, limits.max_records)?;
    }
    interaction::check_frame(&input.interaction)?;
    draft.clock()?;
    input_buffer::ingest_into(&mut draft.state, &input.input, DEFAULT_INPUT_TTL)?;
    draft.expire()?;
    draft.periodic_effects()?;
    let requests = draft.commands(&input.commands)?;
    let mut index = input_buffer::InputIndex::new(&draft.state);
    draft.transitions(requests, &mut index)?;
    let mut frame = combat::hits::Projections::new(&input.combat);
    draft.timeline(&mut frame)?;
    let hits = draft.sample_combat(&frame)?;
    let interactions =
        interaction::plan_indexed(catalog, &draft.state, &input.interaction, &index)?;
    draft.resolve_combat(&hits, &frame)?;
    let reactions = draft.resolve_interactions(interactions)?;
    draft.reactions(reactions)?;
    bound(
        "pending settled effects",
        state
            .pending_settled_effects
            .len()
            .saturating_add(draft.output.settled.len()),
        limits.max_records,
    )?;
    draft
        .state
        .pending_settled_effects
        .extend_from_slice(&draft.output.settled);
    bump(&mut draft.state.sim_tick.0)?;

    check_state_budgets(&draft.state, catalog, limits)?;
    Ok((draft.state, draft.output))
}

pub fn plan_tick(
    catalog: &GameplayCatalogAsset,
    state: &GameplayState,
    input: &GameplayTickInput,
) -> Result<TickPlan, GameplayError> {
    let (next, output) = simulate_tick(catalog, state, input)?;
    Ok(TickPlan {
        origin: state.clone(),
        next,
        output,
    })
}

pub fn commit_tick(
    state: &mut GameplayState,
    mut plan: TickPlan,
) -> Result<GameplayTickOutput, GameplayError> {
    // Only retirement of a contiguous, already published prefix may interleave with a plan.
    let retired = plan
        .origin
        .pending_settled_effects
        .len()
        .saturating_sub(state.pending_settled_effects.len());
    plan.origin.pending_settled_effects.drain(..retired);
    if *state != plan.origin {
        return Err(GameplayError::StaleRevision);
    }
    plan.next.pending_settled_effects.drain(..retired);
    *state = plan.next;
    Ok(plan.output)
}

pub fn step_tick(
    catalog: &GameplayCatalogAsset,
    state: &mut GameplayState,
    input: &GameplayTickInput,
) -> Result<GameplayTickOutput, GameplayError> {
    // Exclusive access spans the whole operation, so no origin copy is needed.
    let (next, output) = simulate_tick(catalog, state, input)?;
    *state = next;
    Ok(output)
}

#[cfg(feature = "runtime")]
impl GameplayState {
    /// Retire fully published ticks. Reapply the host's delivery frontier after a restore.
    /// If the cumulative record budget fills, publish and retire before retrying the tick.
    pub fn retire_settled(&mut self, boundary: nara_app::SettlementBoundary) -> usize {
        let n = self
            .pending_settled_effects
            .partition_point(|e| e.sim_tick.0 < boundary.completed_fixed_tick);
        self.pending_settled_effects.drain(..n);
        n
    }

    /// Retire through the last acknowledged key (inclusive), even within a tick.
    /// The host retains this cursor outside rollback and advances it only on successful publication.
    pub fn retire_settled_prefix(&mut self, through: (SimTick, ActorKey, u32)) -> usize {
        let n = self
            .pending_settled_effects
            .partition_point(|e| (e.sim_tick, e.actor, e.ordinal) <= through);
        self.pending_settled_effects.drain(..n);
        n
    }

    /// Read-only observation of the committed branch. The host owns ECS publication.
    pub fn gameplay_status(&self) -> GameplayStatus {
        crate::observation::project_status(self)
    }
}
