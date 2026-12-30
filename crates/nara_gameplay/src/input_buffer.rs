use crate::*;
use std::collections::BTreeSet;

/// Standalone reset invalidates plans that captured the previous buffer.
pub fn apply_buffer_reset(
    state: &mut GameplayState,
    all: bool,
    seats: &[InputSeatId],
) -> Result<(), GameplayError> {
    sim::bump(&mut state.revision)?;
    reset(state, all, seats);
    Ok(())
}

pub(crate) fn reset(state: &mut GameplayState, all: bool, seats: &[InputSeatId]) {
    let seats: BTreeSet<_> = seats.iter().copied().collect();
    let keep = |s: &InputSeatId| !all && !seats.contains(s);
    state.input.seats.retain(|seat, _| keep(seat));
    state.input.held.retain(|(seat, _), _| keep(seat));
    state.interactions.holds.retain(|seat, _| keep(seat));
    state
        .interactions
        .release_latches
        .retain(|(seat, _)| keep(seat));
}

pub fn ingest(
    state: &mut GameplayState,
    frame: &GameplayInputFrame,
    ttl: NonZeroTickSpan,
) -> Result<(), GameplayError> {
    let mut next = state.clone();
    ingest_into(&mut next, frame, ttl)?;
    check_record_budget(&next, GameplayLimits::MAX)?;
    sim::bump(&mut next.revision)?;
    *state = next;
    Ok(())
}

pub(crate) fn ingest_into(
    state: &mut GameplayState,
    frame: &GameplayInputFrame,
    ttl: NonZeroTickSpan,
) -> Result<(), GameplayError> {
    let mut reset_seats = frame.reset_seats.clone();
    let mut seen = BTreeSet::new();
    for (ordinal, &(seat, key)) in frame.seat_bindings.iter().enumerate() {
        if !seen.insert(seat) {
            return Err(GameplayError::InvalidInput {
                ordinal,
                reason: "duplicate seat binding",
            });
        }
        if !state.actors.contains_key(&key) {
            return Err(GameplayError::UnknownActor(key));
        }
        if state
            .input
            .seat_bindings
            .insert(seat, key)
            .is_some_and(|old| old != key)
        {
            reset_seats.push(seat);
        }
    }
    reset(state, frame.reset_all, &reset_seats);
    // Expired intents no longer count against capacity on this clock edge.
    expire(state);
    let buffer = &mut state.input;
    // Held values describe the final sample. A start without a sample is also
    // usable on its own tick. An explicit release always breaks a prior hold.
    buffer.held.clear();
    let binding = |seat: &InputSeatId, action: &ActionId, ordinal| {
        if action.0.is_empty() || action.0.len() > GameplayLimits::MAX.max_id_bytes {
            return Err(GameplayError::InvalidInput {
                ordinal,
                reason: "invalid action",
            });
        }
        buffer
            .seat_bindings
            .get(seat)
            .copied()
            .ok_or(GameplayError::InvalidInput {
                ordinal,
                reason: "unbound seat",
            })
    };
    for (ordinal, edge) in frame.edges.iter().enumerate() {
        let actor = binding(&edge.seat, &edge.action_id, ordinal)?;
        let clock = &state
            .actors
            .get(&actor)
            .ok_or(GameplayError::UnknownActor(actor))?
            .clock;
        let expires_at = ActorTick(
            clock
                .tick
                .0
                .checked_add(u64::from(ttl.get()))
                .ok_or(GameplayError::Overflow)?,
        );
        let queue = buffer.seats.entry(edge.seat).or_default();
        bound(
            "buffer per seat",
            queue.len() + 1,
            GameplayLimits::MAX.max_buffer_per_seat,
        )?;
        let token = buffer.next_token;
        sim::bump(&mut buffer.next_token.0)?;
        queue.push_back(BufferedIntent {
            actor,
            token,
            action_id: edge.action_id.clone(),
            phase: edge.phase,
            value: edge.value,
            expires_at,
        });
        let key = (edge.seat, edge.action_id.clone());
        match edge.phase {
            GameplayInputPhase::Started | GameplayInputPhase::Changed => {
                buffer.held.insert(key, edge.value);
            }
            GameplayInputPhase::Released => {
                buffer.held.remove(&key);
                state.interactions.release_latches.remove(&key);
                if state
                    .interactions
                    .holds
                    .get(&edge.seat)
                    .is_some_and(|h| h.action_id == edge.action_id)
                {
                    state.interactions.holds.remove(&edge.seat);
                }
            }
        }
    }
    let mut samples = BTreeSet::new();
    for (ordinal, held) in frame.held.iter().enumerate() {
        let actor = binding(&held.seat, &held.action_id, ordinal)?;
        if !state.actors.contains_key(&actor) {
            return Err(GameplayError::UnknownActor(actor));
        }
        if !samples.insert((held.seat, &held.action_id)) {
            return Err(GameplayError::InvalidInput {
                ordinal,
                reason: "duplicate held action",
            });
        }
        buffer
            .held
            .insert((held.seat, held.action_id.clone()), held.value);
    }
    state
        .interactions
        .release_latches
        .retain(|k| buffer.held.contains_key(k));
    state
        .interactions
        .holds
        .retain(|seat, h| buffer.held.contains_key(&(*seat, h.action_id.clone())));
    Ok(())
}

pub(crate) fn expire(state: &mut GameplayState) {
    state.input.seats.retain(|seat, queue| {
        queue.retain(|intent| {
            state.input.seat_bindings.get(seat) == Some(&intent.actor)
                && state
                    .actors
                    .get(&intent.actor)
                    .is_some_and(|a| a.clock.tick < intent.expires_at)
        });
        !queue.is_empty()
    });
}

pub fn consume(
    buffer: &mut GameplayInputBuffer,
    actor: ActorKey,
    token: InputToken,
) -> Result<BufferedIntent, GameplayError> {
    for (seat, queue) in &mut buffer.seats {
        if buffer.seat_bindings.get(seat) == Some(&actor)
            && let Some(i) = queue
                .iter()
                .position(|i| i.actor == actor && i.token == token)
        {
            return queue.remove(i).ok_or(GameplayError::StaleRevision);
        }
    }
    Err(GameplayError::StaleRevision)
}

impl CoyoteState {
    pub fn observe_grounded(&mut self, grounded: bool, tick: ActorTick) {
        self.grounded = grounded;
        if grounded {
            self.last_grounded = Some(tick);
            self.consumed = false;
        }
    }
    pub fn try_consume(&mut self, tick: ActorTick, grace: TickSpan) -> bool {
        if self.consumed
            || !self.last_grounded.is_some_and(|last| {
                tick.0
                    .checked_sub(last.0)
                    .is_some_and(|elapsed| elapsed <= u64::from(grace.0))
            })
        {
            return false;
        }
        self.consumed = true;
        true
    }
}

/// Immutable selection for a tick. Commands may remove actors, so construct
/// after commands. A transition can spend at most one token per actor.
#[derive(Default)]
pub(crate) struct InputIndex {
    tokens: std::collections::BTreeMap<(ActorKey, InputToken), (InputSeatId, ActionId)>,
    presses: std::collections::BTreeMap<(ActorKey, ActionId), Vec<(InputToken, InputSeatId)>>,
    held: std::collections::BTreeMap<(ActorKey, ActionId), Vec<InputSeatId>>,
}
impl InputIndex {
    pub fn new(state: &GameplayState) -> Self {
        let mut index = Self::default();
        for (&seat, queue) in &state.input.seats {
            let Some(&actor) = state.input.seat_bindings.get(&seat) else {
                continue;
            };
            let Some(a) = state.actors.get(&actor) else {
                continue;
            };
            for i in queue {
                if i.actor == actor
                    && i.phase == GameplayInputPhase::Started
                    && i.expires_at > a.clock.tick
                {
                    index
                        .tokens
                        .insert((actor, i.token), (seat, i.action_id.clone()));
                    index
                        .presses
                        .entry((actor, i.action_id.clone()))
                        .or_default()
                        .push((i.token, seat));
                }
            }
        }
        for presses in index.presses.values_mut() {
            presses.sort_unstable();
        }
        for (seat, action) in state.input.held.keys() {
            if let Some(&actor) = state.input.seat_bindings.get(seat) {
                index
                    .held
                    .entry((actor, action.clone()))
                    .or_default()
                    .push(*seat);
            }
        }
        index
    }
    pub fn token(&self, actor: ActorKey, token: InputToken) -> Option<&(InputSeatId, ActionId)> {
        self.tokens.get(&(actor, token))
    }
    pub fn press(
        &self,
        state: &GameplayState,
        actor: ActorKey,
        action: &ActionId,
    ) -> Option<(InputSeatId, InputToken)> {
        self.presses
            .get(&(actor, action.clone()))?
            .iter()
            .find_map(|&(token, seat)| {
                state
                    .input
                    .seats
                    .get(&seat)?
                    .iter()
                    .any(|i| i.token == token)
                    .then_some((seat, token))
            })
    }
    pub fn held(
        &self,
        actor: ActorKey,
        action: &ActionId,
    ) -> impl Iterator<Item = InputSeatId> + '_ {
        self.held
            .get(&(actor, action.clone()))
            .into_iter()
            .flatten()
            .copied()
    }
}

pub(crate) fn consume_at(
    buffer: &mut GameplayInputBuffer,
    actor: ActorKey,
    (seat, token): (InputSeatId, InputToken),
) -> Result<BufferedIntent, GameplayError> {
    let queue = buffer
        .seats
        .get_mut(&seat)
        .ok_or(GameplayError::StaleRevision)?;
    let i = queue
        .iter()
        .position(|i| i.actor == actor && i.token == token)
        .ok_or(GameplayError::StaleRevision)?;
    queue.remove(i).ok_or(GameplayError::StaleRevision)
}
