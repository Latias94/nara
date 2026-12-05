use std::{collections::BTreeMap, time::Duration};

use nara_ecs::Resource;

use crate::InputSeatId;

/// Single-use action presses retained per seat for a caller-defined interval of simulation time.
/// [`crate::InputPlugin`] ages the buffer once per input frame using the virtual frame delta.
#[derive(Debug, Default, Resource)]
pub struct ActionBuffer(BTreeMap<InputSeatId, BTreeMap<Box<str>, Duration>>);

impl ActionBuffer {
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
            self.0.entry(seat).or_default().insert(action, lifetime);
        }
    }

    pub fn tick(&mut self, delta: Duration) {
        self.0.retain(|_, actions| {
            actions.retain(|_, remaining| {
                *remaining = remaining.saturating_sub(delta);
                !remaining.is_zero()
            });
            !actions.is_empty()
        });
    }

    pub fn consume(&mut self, action: &str) -> bool {
        self.consume_for_seat(InputSeatId::PRIMARY, action)
    }

    pub fn consume_for_seat(&mut self, seat: InputSeatId, action: &str) -> bool {
        let Some(actions) = self.0.get_mut(&seat) else {
            return false;
        };
        let consumed = actions.remove(action).is_some();
        if actions.is_empty() {
            self.0.remove(&seat);
        }
        consumed
    }
}
