/// Frame plan for the mock renderer. Fixed ticks update logical gameplay time.
/// The display boundary supplies the single output delta, even on zero-tick or paused frames.
/// A direct mixer drive supplies its own output delta instead of invoking both phases.
#[derive(Default)]
pub struct MockOutputTimeline {
    gameplay_elapsed: std::time::Duration,
}

impl MockOutputTimeline {
    /// Pass the result to the mock backend even when zero so it can maintain and retire sources.
    pub fn advance_clock(
        &mut self,
        clock: crate::AudioClockMode,
        elapsed: std::time::Duration,
    ) -> std::time::Duration {
        match clock {
            crate::AudioClockMode::Gameplay => {
                self.gameplay_elapsed = self.gameplay_elapsed.saturating_add(elapsed);
                std::time::Duration::ZERO
            }
            crate::AudioClockMode::Realtime => elapsed,
        }
    }

    #[cfg(test)]
    pub fn gameplay_elapsed(&self) -> std::time::Duration {
        self.gameplay_elapsed
    }
}

/// Carry an exact fractional nanosecond between output formats. Reduce the rate
/// ratio on format changes instead of rounding a frame count at every switch.
#[derive(Default)]
pub(super) struct Position {
    nanos: u64,
    fraction: u128,
    denominator: u128,
}

impl Position {
    pub fn advance(&mut self, frames: usize, rate: u32) -> u64 {
        let rate = u128::from(rate);
        self.denominator = self.denominator.max(1);
        if !self.denominator.is_multiple_of(rate) {
            let (mut a, mut b) = (self.denominator, rate);
            while b != 0 {
                (a, b) = (b, a % b);
            }
            let factor = rate / a;
            if self.denominator > u128::MAX / factor / 1_000_000_000_000 {
                // Many mutually prime device rates. Bound the carry to one nanosecond.
                self.denominator = rate;
                self.fraction = 0;
            } else {
                self.denominator *= factor;
                self.fraction *= factor;
            }
        }
        self.fraction += frames as u128 * 1_000_000_000 * (self.denominator / rate);
        self.nanos += (self.fraction / self.denominator) as u64;
        self.fraction %= self.denominator;
        self.nanos
    }
}
