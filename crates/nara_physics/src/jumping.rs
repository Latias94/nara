use std::time::Duration;

use nara_app::{FixedBytes, FixedCheckpoint};
use nara_ecs::{Component, Entity, World};

/// Grounded grace period refreshed by support during a fixed tick.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CoyoteTimer {
    duration: Duration,
    remaining: Duration,
}

impl CoyoteTimer {
    #[must_use]
    pub const fn new(duration: Duration) -> Self {
        Self {
            duration,
            remaining: Duration::ZERO,
        }
    }

    /// Updates the grace period and returns whether the character can jump.
    pub fn tick(&mut self, delta: Duration, grounded: bool) -> bool {
        self.remaining = if grounded {
            self.duration
        } else {
            self.remaining.saturating_sub(delta)
        };
        grounded || !self.remaining.is_zero()
    }

    pub fn clear(&mut self) {
        self.remaining = Duration::ZERO;
    }
}

/// Jump input retained for a fixed duration so a press shortly before landing can be used.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct JumpBuffer {
    duration: Duration,
    remaining: Duration,
}

impl JumpBuffer {
    #[must_use]
    pub const fn new(duration: Duration) -> Self {
        Self {
            duration,
            remaining: Duration::ZERO,
        }
    }

    /// Updates the buffer and returns whether a jump is requested.
    pub fn tick(&mut self, delta: Duration, pressed: bool) -> bool {
        self.remaining = if pressed {
            self.duration
        } else {
            self.remaining.saturating_sub(delta)
        };
        pressed || !self.remaining.is_zero()
    }

    pub fn clear(&mut self) {
        self.remaining = Duration::ZERO;
    }
}

/// Fixed-step jump timing shared by planar and spatial characters.
/// Checkpoint registration is opt-in. Portable rollback also needs a matching
/// participant for this gameplay component in the application's network plan.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct JumpTimers {
    pub coyote: CoyoteTimer,
    pub buffer: JumpBuffer,
}

impl JumpTimers {
    #[must_use]
    pub const fn new(coyote_time: Duration, jump_buffer: Duration) -> Self {
        Self {
            coyote: CoyoteTimer::new(coyote_time),
            buffer: JumpBuffer::new(jump_buffer),
        }
    }

    /// Ages both windows and consumes them if a buffered or new jump is allowed.
    #[must_use]
    pub fn tick(&mut self, delta: Duration, grounded: bool, jump_pressed: bool) -> bool {
        let supported = self.coyote.tick(delta, grounded);
        let requested = self.buffer.tick(delta, jump_pressed);
        if supported && requested {
            self.coyote.clear();
            self.buffer.clear();
            true
        } else {
            false
        }
    }
}

impl FixedCheckpoint for JumpTimers {
    const KEY: &'static str = "nara.jump-timers.v1";
    fn same_fixed_state(&self, saved: &Self) -> bool {
        self == saved
    }
    fn encode(&self, _: &World, _: Entity, out: &mut FixedBytes<'_>) {
        out.duration(self.coyote.duration);
        out.duration(self.coyote.remaining);
        out.duration(self.buffer.duration);
        out.duration(self.buffer.remaining);
    }
}

#[test]
fn jump_checkpoint_tracks_both_configuration_and_remaining_time() {
    let mut world = World::new();
    let entity = world.spawn_empty().id();
    let bytes = |timers: JumpTimers| {
        let mut out = FixedBytes::new(&|_| None);
        timers.encode(&world, entity, &mut out);
        out.try_finish().unwrap()
    };
    let step = Duration::from_nanos(1);
    let initial = JumpTimers::new(step, step);
    let mut supported = initial;
    let mut buffered = initial;
    assert!(!supported.tick(step, true, false));
    assert!(!buffered.tick(step, false, true));
    for other in [
        JumpTimers::new(step, step * 2),
        JumpTimers::new(step * 2, step),
        supported,
        buffered,
    ] {
        assert!(!initial.same_fixed_state(&other));
        assert_ne!(bytes(initial), bytes(other));
    }
}
