use std::{collections::BTreeMap, time::Duration};

use nara_ecs::Resource;

/// Single-use action presses retained for a caller-defined interval of simulation time.
#[derive(Debug, Default, Resource)]
pub struct ActionBuffer(BTreeMap<Box<str>, Duration>);

impl ActionBuffer {
    /// Records an action or refreshes its lifetime. A zero lifetime expires it immediately.
    pub fn record(&mut self, action: impl Into<Box<str>>, lifetime: Duration) {
        let action = action.into();
        if lifetime.is_zero() {
            self.0.remove(action.as_ref());
        } else {
            self.0.insert(action, lifetime);
        }
    }

    pub fn tick(&mut self, delta: Duration) {
        self.0.retain(|_, remaining| {
            *remaining = remaining.saturating_sub(delta);
            !remaining.is_zero()
        });
    }

    pub fn consume(&mut self, action: &str) -> bool {
        self.0.remove(action).is_some()
    }
}
