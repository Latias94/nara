//! The only publication point is commit_tick. Earlier stages own a private branch.
use crate::*;
use std::collections::BTreeSet;

pub(crate) fn limit(
    budget: &'static str,
    limit: usize,
    actual: usize,
) -> Result<(), GameplayError> {
    if actual > limit {
        Err(GameplayError::LimitExceeded {
            budget,
            limit,
            actual,
        })
    } else {
        Ok(())
    }
}

pub(crate) fn bump(revision: &mut u64) -> Result<(), GameplayError> {
    *revision = revision.checked_add(1).ok_or(GameplayError::Overflow)?;
    Ok(())
}

pub(crate) fn validate_binding(
    catalog: &GameplayCatalogAsset,
    state: &GameplayState,
) -> Result<(), GameplayError> {
    if catalog.digest() != state.binding.catalog_digest {
        return Err(GameplayError::CatalogMismatch {
            expected: state.binding.catalog_digest,
            actual: catalog.digest(),
        });
    }
    if catalog.binding() != state.binding {
        return Err(GameplayError::InvalidState);
    }
    Ok(())
}

pub(crate) struct Draft<'a> {
    pub catalog: &'a GameplayCatalogAsset,
    pub state: GameplayState,
    pub output: GameplayTickOutput,
    pub frozen: BTreeSet<ActorKey>,
    mutations: usize,
}

impl<'a> Draft<'a> {
    pub fn new(
        catalog: &'a GameplayCatalogAsset,
        state: &GameplayState,
    ) -> Result<Self, GameplayError> {
        validate_binding(catalog, state)?;
        Ok(Self {
            catalog,
            state: state.clone(),
            output: GameplayTickOutput {
                sim_tick: state.sim_tick,
                ..Default::default()
            },
            frozen: BTreeSet::new(),
            mutations: 0,
        })
    }

    // Charge commands, transitions, events, hits, triggers, effect operations,
    // grants and attribute writes against one shared limit across all stages.
    pub fn charge(&mut self, n: usize) -> Result<(), GameplayError> {
        self.mutations = self.mutations.saturating_add(n);
        limit(
            "mutations per tick",
            GameplayLimits::MAX.max_mutations_per_tick,
            self.mutations,
        )
    }

    pub fn actor_mut(&mut self, actor: ActorKey) -> Result<&mut GameplayActor, GameplayError> {
        self.state
            .actors
            .get_mut(&actor)
            .ok_or(GameplayError::UnknownActor(actor))
    }

    pub fn modify(
        &mut self,
        target: ActorKey,
        delta: &AttributeDelta,
    ) -> Result<(), GameplayError> {
        self.charge(1)?;
        let catalog = self.catalog;
        let actor = self.actor_mut(target)?;
        attributes::adjust_base(catalog, actor, &delta.attribute_id, delta.amount)?;
        self.recompute(target)
    }

    pub fn recompute(&mut self, target: ActorKey) -> Result<(), GameplayError> {
        let actor = self
            .state
            .actors
            .get_mut(&target)
            .ok_or(GameplayError::UnknownActor(target))?;
        let before = actor.attributes.current.clone();
        attributes::recompute(self.catalog, actor)?;
        bump(&mut actor.revision)?;
        for (attribute, &value) in &actor.attributes.current {
            if before.get(attribute) != Some(&value) {
                self.output.events.push(GameplayEvent::AttributeChanged {
                    actor: target,
                    attribute: attribute.clone(),
                    value,
                });
            }
        }
        Ok(())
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
        input_buffer::expire(&mut self.state);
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
        handled: &BTreeSet<usize>,
    ) -> Result<Vec<&'a TransitionRequest>, GameplayError> {
        let mut requests = Vec::new();
        let catalog = self.catalog;
        for (i, cmd) in commands.iter().enumerate() {
            if handled.contains(&i) {
                continue;
            }
            match cmd {
                GameplayCommand::Spawn(key) => {
                    if self.state.actors.contains_key(key) {
                        return Err(GameplayError::InvalidState);
                    }
                    self.state
                        .actors
                        .insert(*key, GameplayActor::new(*key, catalog));
                    self.output.events.push(GameplayEvent::Spawned(*key));
                }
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

    fn transitions(&mut self, requests: Vec<&TransitionRequest>) -> Result<(), GameplayError> {
        let mut started = BTreeSet::new();
        for request in requests {
            let actor = request.actor;
            let outcome = if started.contains(&actor) || self.frozen.contains(&actor) {
                TransitionOutcome::Rejected
            } else {
                combat::try_transition(self.catalog, &mut self.state, request)?
            };
            if outcome != TransitionOutcome::Rejected {
                started.insert(actor);
                let spec = self
                    .catalog
                    .ability(&request.ability_id)
                    .ok_or(GameplayError::InvalidState)?;
                self.charge(1 + spec.costs.len())?;
            }
            self.output
                .events
                .push(GameplayEvent::Transition { actor, outcome });
        }
        for actor in self.state.actors.values_mut() {
            if !self.frozen.contains(&actor.key) {
                actor.combat.stagger_remaining.0 =
                    actor.combat.stagger_remaining.0.saturating_sub(1);
            }
        }
        Ok(())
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
            let spec = self
                .catalog
                .interactable(&id)
                .ok_or(GameplayError::InvalidState)?;
            if spec.mode == InteractionMode::Press {
                let token = interaction::press(&self.state, actor, &spec.action_id)
                    .ok_or(GameplayError::StaleRevision)?;
                input_buffer::consume(&mut self.state.input, actor, token)?;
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
        for index in 0..self.output.hits.hits.len() {
            let hit = &self.output.hits.hits[index];
            let key = hit.key;
            for id in hit.effects.clone() {
                self.apply(key.attack.actor, key.target, &id, 1)?;
            }
        }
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

pub fn plan_tick(
    catalog: &GameplayCatalogAsset,
    state: &GameplayState,
    input: &GameplayTickInput,
) -> Result<TickPlan, GameplayError> {
    if state.sim_tick != input.sim_tick {
        return Err(GameplayError::TickMismatch {
            expected: state.sim_tick,
            actual: input.sim_tick,
        });
    }
    let limits = GameplayLimits::MAX;
    limit(
        "interaction candidates",
        limits.max_interaction_candidates,
        input.interaction.candidates.len(),
    )?;
    limit(
        "mutations per tick",
        limits.max_mutations_per_tick,
        input.commands.len(),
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
        input.interaction.actors.len(),
    ] {
        limit("frame records", limits.max_records, count)?;
    }
    draft.clock()?;
    input_buffer::ingest_into(&mut draft.state, &input.input, DEFAULT_INPUT_TTL)?;
    draft.expire()?;
    let handled = draft.refresh_existing(&input.commands)?;
    draft.periodic_effects()?;
    let requests = draft.commands(&input.commands, &handled)?;
    draft.transitions(requests)?;
    let mut frame = input.combat.clone();
    draft.timeline(&mut frame)?;
    let hits = draft.sample_combat(&frame)?;
    let interactions = interaction::plan_interactions(catalog, &draft.state, &input.interaction)?;
    draft.resolve_combat(&hits)?;
    let reactions = draft.resolve_interactions(interactions)?;
    draft.reactions(reactions)?;
    limit(
        "pending settled effects",
        limits.max_records,
        state
            .pending_settled_effects
            .len()
            .saturating_add(draft.output.settled.len()),
    )?;
    draft
        .state
        .pending_settled_effects
        .extend_from_slice(&draft.output.settled);
    bump(&mut draft.state.sim_tick.0)?;

    Ok(TickPlan {
        sim_tick: state.sim_tick,
        revision: state.revision,
        catalog_digest: catalog.digest(),
        next: draft.state,
        output: draft.output,
    })
}

pub fn commit_tick(
    state: &mut GameplayState,
    plan: TickPlan,
) -> Result<GameplayTickOutput, GameplayError> {
    if state.sim_tick != plan.sim_tick
        || state.revision != plan.revision
        || state.binding.catalog_digest != plan.catalog_digest
        || state.binding != plan.next.binding
    {
        return Err(GameplayError::StaleRevision);
    }
    *state = plan.next;
    // Only committed outputs are delivered to host observation and presentation.
    Ok(plan.output)
}

pub fn step_tick(
    catalog: &GameplayCatalogAsset,
    state: &mut GameplayState,
    input: &GameplayTickInput,
) -> Result<GameplayTickOutput, GameplayError> {
    let plan = plan_tick(catalog, state, input)?;
    commit_tick(state, plan)
}

#[cfg(feature = "runtime")]
impl GameplayState {
    /// Read-only observation of the committed branch. The host owns ECS publication.
    pub fn gameplay_status(&self) -> GameplayStatus {
        let bounded = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
        GameplayStatus {
            sim_tick: self.sim_tick.0,
            actor_count: bounded(self.actors.len()),
            active_effects: self.actors.values().fold(0u32, |total, actor| {
                total.saturating_add(bounded(actor.effects.len()))
            }),
            pending_settled_effects: bounded(self.pending_settled_effects.len()),
        }
    }
}
