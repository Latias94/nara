use std::{collections::BTreeMap, time::Duration};

use nara_ecs::Resource;

use crate::{ActionContext, ActionEdge, ActionMaps, ActionPhase, InputSeatId, PausePolicy};

/// Single-use action presses retained per seat for a caller-defined interval of simulation time.
/// [`crate::InputPlugin`] ages it once per fixed tick, then records configured presses from
/// that tick's input snapshot. A press in a frame without a fixed step cannot expire before
/// simulation first sees it. Consume a buffered press only when gameplay can act on it.
#[derive(Debug, Default, Resource)]
pub struct ActionBuffer {
    windows: BTreeMap<Box<str>, Duration>,
    pending: BTreeMap<InputSeatId, BTreeMap<Box<str>, Duration>>,
}

/// Pending buffered presses at a fixed checkpoint. Window definitions belong to the live buffer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ActionBufferSnapshot(BTreeMap<InputSeatId, BTreeMap<Box<str>, Duration>>);

impl ActionBufferSnapshot {
    pub fn presses(&self) -> impl Iterator<Item = (InputSeatId, &str, Duration)> {
        self.0.iter().flat_map(|(&seat, actions)| {
            actions
                .iter()
                .map(move |(action, &remaining)| (seat, action.as_ref(), remaining))
        })
    }
}

impl ActionBuffer {
    pub fn snapshot(&self) -> ActionBufferSnapshot {
        ActionBufferSnapshot(self.pending.clone())
    }

    pub fn restore(&mut self, snapshot: &ActionBufferSnapshot) {
        self.pending.clone_from(&snapshot.0);
    }

    /// Automatically records presses of a gameplay action independently for each input seat.
    /// A zero lifetime disables automatic recording for that action.
    #[must_use]
    pub fn with_window(mut self, action: impl Into<Box<str>>, lifetime: Duration) -> Self {
        let action = action.into();
        if lifetime.is_zero() {
            self.windows.remove(action.as_ref());
        } else {
            self.windows.insert(action, lifetime);
        }
        self
    }

    /// Records an action or refreshes its lifetime. A zero lifetime expires it immediately.
    pub fn record(&mut self, action: impl Into<Box<str>>, lifetime: Duration) {
        self.record_for_seat(InputSeatId::PRIMARY, action, lifetime);
    }

    pub fn record_for_seat(
        &mut self,
        seat: InputSeatId,
        action: impl Into<Box<str>>,
        lifetime: Duration,
    ) {
        let action = action.into();
        if lifetime.is_zero() {
            self.consume_for_seat(seat, &action);
        } else {
            self.pending
                .entry(seat)
                .or_default()
                .insert(action, lifetime);
        }
    }

    pub fn tick(&mut self, delta: Duration) {
        self.pending.retain(|_, actions| {
            actions.retain(|_, remaining| {
                *remaining = remaining.saturating_sub(delta);
                !remaining.is_zero()
            });
            !actions.is_empty()
        });
    }

    pub(crate) fn advance(&mut self, delta: Duration, edges: &[ActionEdge]) {
        self.tick(delta);
        if self.windows.is_empty() {
            return;
        }
        for edge in edges {
            if edge.phase == ActionPhase::Started
                && edge.context.as_str() == ActionContext::GAMEPLAY_NAME
                && let Some(&lifetime) = self.windows.get(edge.action.as_str())
            {
                self.record_for_seat(edge.seat, edge.action.as_str(), lifetime);
            }
        }
    }

    /// Discards every pending buffered press across all seats while keeping window definitions.
    pub fn clear(&mut self) {
        self.pending.clear();
    }

    pub(crate) fn discard_paused(&mut self, maps: &ActionMaps) {
        let gameplay = ActionContext::gameplay();
        self.pending.retain(|&seat, _| {
            maps.get(seat).and_then(|map| map.pause_policy(&gameplay)) != Some(PausePolicy::Discard)
        });
    }

    pub fn consume(&mut self, action: &str) -> bool {
        self.consume_for_seat(InputSeatId::PRIMARY, action)
    }

    pub fn consume_for_seat(&mut self, seat: InputSeatId, action: &str) -> bool {
        let Some(actions) = self.pending.get_mut(&seat) else {
            return false;
        };
        let consumed = actions.remove(action).is_some();
        if actions.is_empty() {
            self.pending.remove(&seat);
        }
        consumed
    }
}
