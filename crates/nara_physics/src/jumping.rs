use std::time::Duration;

use nara_ecs::Component;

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
