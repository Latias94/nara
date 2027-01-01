use std::{collections::BTreeMap, time::Duration};

use nara_ecs::Resource;

use crate::{ActionContext, ActionEdge, ActionPhase, InputSeatId};

type Presses = BTreeMap<InputSeatId, BTreeMap<Box<str>, Duration>>;

/// Single-use action presses retained per seat for a caller-defined interval of simulation time.
/// [`crate::InputPlugin`] ages it once per fixed tick, then records configured presses from
/// that tick's input snapshot. A press in a frame without a fixed step cannot expire before
/// simulation first sees it. Consume a buffered press only when gameplay can act on it.
#[derive(Debug, Default, Resource)]
pub struct ActionBuffer {
    windows: BTreeMap<Box<str>, Duration>,
    expired: u64,
    discarded: u64,
    pending: Presses,
}

/// Pending buffered presses at a fixed checkpoint. Window definitions belong to the live buffer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ActionBufferSnapshot(Presses);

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
    pub(crate) fn pending_seats(&self) -> impl Iterator<Item = InputSeatId> + '_ {
        self.pending.keys().copied()
    }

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
                self.expired = self.expired.saturating_add(u64::from(remaining.is_zero()));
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
        self.discarded = self.discarded.saturating_add(self.count() as u64);
        self.pending.clear();
    }

    pub(crate) fn discard_seats(&mut self, seats: &[InputSeatId]) {
        for seat in seats {
            if let Some(p) = self.pending.remove(seat) {
                self.discarded = self.discarded.saturating_add(p.len() as u64);
            }
        }
    }

    fn count(&self) -> usize {
        self.pending.values().map(BTreeMap::len).sum()
    }
    pub(crate) fn summary(&self) -> crate::InputBufferSummary {
        crate::InputBufferSummary {
            pending: self.count().try_into().unwrap_or(u32::MAX),
            expired: self.expired,
            discarded: self.discarded,
        }
    }
    pub(crate) fn buffers(&self, edge: &ActionEdge) -> bool {
        edge.phase == ActionPhase::Started
            && edge.context.as_str() == ActionContext::GAMEPLAY_NAME
            && self.windows.contains_key(edge.action.as_str())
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
