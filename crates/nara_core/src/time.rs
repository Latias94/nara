use std::time::Duration;

/// Controls whether a [`Timer`] stops after its duration or repeats automatically.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum TimerMode {
    /// Runs once and stays finished until reset or moved below its duration.
    #[default]
    Once,
    /// Wraps around on completion and records how many intervals elapsed in the tick.
    Repeating,
}

/// Tracks countdown progress with one-shot or repeating completion semantics.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Timer {
    duration: Duration,
    elapsed: Duration,
    mode: TimerMode,
    finished: bool,
    times_finished_this_tick: u32,
    paused: bool,
}

impl Default for Timer {
    fn default() -> Self {
        Self::new(Duration::ZERO, TimerMode::Once)
    }
}

impl Timer {
    /// Creates a timer with the supplied duration and mode.
    #[must_use]
    pub const fn new(duration: Duration, mode: TimerMode) -> Self {
        Self {
            duration,
            elapsed: Duration::ZERO,
            mode,
            finished: false,
            times_finished_this_tick: 0,
            paused: false,
        }
    }

    /// Creates a timer from a finite nonnegative number of seconds.
    /// Negative or non-finite values clamp to zero.
    #[must_use]
    pub fn from_seconds(seconds: f32, mode: TimerMode) -> Self {
        let duration = if seconds.is_finite() && seconds > 0.0 {
            Duration::try_from_secs_f32(seconds).unwrap_or(Duration::MAX)
        } else {
            Duration::ZERO
        };
        Self::new(duration, mode)
    }

    /// Advances the timer by `delta` unless paused.
    pub fn tick(&mut self, delta: Duration) -> &mut Self {
        if self.paused {
            self.times_finished_this_tick = 0;
            if self.mode == TimerMode::Repeating {
                self.finished = false;
            }
            return self;
        }

        if self.mode == TimerMode::Once && self.finished {
            self.times_finished_this_tick = 0;
            return self;
        }

        self.elapsed = self.elapsed.saturating_add(delta);
        if self.elapsed >= self.duration {
            match self.mode {
                TimerMode::Once => {
                    self.elapsed = self.duration;
                    self.finished = true;
                    self.times_finished_this_tick = 1;
                }
                TimerMode::Repeating => {
                    if self.duration.is_zero() {
                        self.elapsed = Duration::ZERO;
                        self.finished = true;
                        self.times_finished_this_tick = 1;
                    } else {
                        let dur_nanos = self.duration.as_nanos();
                        let elapsed_nanos = self.elapsed.as_nanos();
                        let completions = elapsed_nanos / dur_nanos;
                        let remainder = elapsed_nanos % dur_nanos;
                        const NANOS_PER_SECOND: u128 = 1_000_000_000;
                        self.elapsed = Duration::new(
                            (remainder / NANOS_PER_SECOND) as u64,
                            (remainder % NANOS_PER_SECOND) as u32,
                        );
                        self.finished = true;
                        self.times_finished_this_tick =
                            completions.min(u128::from(u32::MAX)) as u32;
                    }
                }
            }
        } else {
            self.finished = false;
            self.times_finished_this_tick = 0;
        }
        self
    }

    #[must_use]
    pub const fn finished(&self) -> bool {
        self.finished
    }

    #[must_use]
    pub const fn just_finished(&self) -> bool {
        self.times_finished_this_tick > 0
    }

    #[must_use]
    pub const fn times_finished_this_tick(&self) -> u32 {
        self.times_finished_this_tick
    }

    #[must_use]
    pub const fn duration(&self) -> Duration {
        self.duration
    }

    pub fn set_duration(&mut self, duration: Duration) {
        self.duration = duration;
        self.reconcile_elapsed();
    }

    #[must_use]
    pub const fn elapsed(&self) -> Duration {
        self.elapsed
    }

    #[must_use]
    pub fn elapsed_secs(&self) -> f32 {
        self.elapsed.as_secs_f32()
    }

    #[must_use]
    pub fn elapsed_secs_f64(&self) -> f64 {
        self.elapsed.as_secs_f64()
    }

    pub fn set_elapsed(&mut self, elapsed: Duration) {
        self.elapsed = elapsed;
        self.reconcile_elapsed();
    }

    fn reconcile_elapsed(&mut self) {
        self.finished = self.mode == TimerMode::Once && self.elapsed >= self.duration;
        if self.finished {
            self.elapsed = self.duration;
        }
        self.times_finished_this_tick = 0;
    }

    #[must_use]
    pub fn remaining(&self) -> Duration {
        self.duration.saturating_sub(self.elapsed)
    }

    #[must_use]
    pub fn remaining_secs(&self) -> f32 {
        self.remaining().as_secs_f32()
    }

    /// Normalized progress in `0.0..=1.0`. A zero-duration timer reports `1.0`.
    #[must_use]
    pub fn fraction(&self) -> f32 {
        if self.duration.is_zero() {
            1.0
        } else {
            (self.elapsed.as_secs_f64() / self.duration.as_secs_f64()).clamp(0.0, 1.0) as f32
        }
    }

    /// Remaining fraction in `0.0..=1.0`.
    #[must_use]
    pub fn fraction_remaining(&self) -> f32 {
        1.0 - self.fraction()
    }

    #[must_use]
    pub const fn mode(&self) -> TimerMode {
        self.mode
    }

    pub fn set_mode(&mut self, mode: TimerMode) {
        if self.mode != mode {
            match mode {
                TimerMode::Repeating if self.finished => {
                    self.elapsed = Duration::ZERO;
                    self.finished = false;
                }
                TimerMode::Once => {
                    self.finished = self.elapsed >= self.duration;
                    if self.finished {
                        self.elapsed = self.duration;
                    }
                }
                TimerMode::Repeating => {}
            }
            self.times_finished_this_tick = 0;
        }
        self.mode = mode;
    }

    #[must_use]
    pub const fn paused(&self) -> bool {
        self.paused
    }

    pub fn pause(&mut self) {
        self.paused = true;
    }

    pub fn unpause(&mut self) {
        self.paused = false;
    }

    pub fn reset(&mut self) {
        self.elapsed = Duration::ZERO;
        self.finished = false;
        self.times_finished_this_tick = 0;
    }
}

/// Measures accumulated elapsed time with pause and reset controls.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Stopwatch {
    elapsed: Duration,
    paused: bool,
}

impl Stopwatch {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            elapsed: Duration::ZERO,
            paused: false,
        }
    }

    pub fn tick(&mut self, delta: Duration) -> &mut Self {
        if !self.paused {
            self.elapsed = self.elapsed.saturating_add(delta);
        }
        self
    }

    #[must_use]
    pub const fn elapsed(&self) -> Duration {
        self.elapsed
    }

    #[must_use]
    pub fn elapsed_secs(&self) -> f32 {
        self.elapsed.as_secs_f32()
    }

    #[must_use]
    pub fn elapsed_secs_f64(&self) -> f64 {
        self.elapsed.as_secs_f64()
    }

    pub fn set_elapsed(&mut self, elapsed: Duration) {
        self.elapsed = elapsed;
    }

    #[must_use]
    pub const fn paused(&self) -> bool {
        self.paused
    }

    pub fn pause(&mut self) {
        self.paused = true;
    }

    pub fn unpause(&mut self) {
        self.paused = false;
    }

    pub fn reset(&mut self) {
        self.elapsed = Duration::ZERO;
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{Stopwatch, Timer, TimerMode};

    #[test]
    fn seeking_or_retiming_reconciles_one_shot_completion() {
        let mut timer = Timer::new(Duration::from_secs(2), TimerMode::Once);
        timer.set_elapsed(Duration::from_secs(3));
        assert!(timer.finished());
        assert!(!timer.just_finished());
        assert_eq!(timer.elapsed_secs_f64(), 2.0);

        timer.set_duration(Duration::from_secs(4));
        assert!(!timer.finished());
        assert_eq!(timer.remaining(), Duration::from_secs(2));
        timer.tick(Duration::from_secs(2));
        assert!(timer.just_finished());

        timer.set_elapsed(Duration::from_millis(1500));
        assert!(!timer.finished());
        assert!(!timer.just_finished());
        timer.set_duration(Duration::from_secs(1));
        assert!(timer.finished());
        assert_eq!(timer.elapsed(), Duration::from_secs(1));
    }

    #[test]
    fn retiming_repeating_timer_leaves_completions_to_the_next_tick() {
        let mut timer = Timer::new(Duration::from_secs(1), TimerMode::Repeating);
        timer.tick(Duration::from_millis(1200));
        assert!(timer.just_finished());
        timer.set_elapsed(Duration::from_millis(600));
        timer.set_duration(Duration::from_millis(250));
        assert!(!timer.finished());
        assert!(!timer.just_finished());
        timer.tick(Duration::ZERO);
        assert_eq!(timer.times_finished_this_tick(), 2);
        assert_eq!(timer.elapsed(), Duration::from_millis(100));
    }

    #[test]
    fn once_timer_finishes_once_and_resets() {
        let mut timer = Timer::from_seconds(1.0, TimerMode::Once);
        assert!(!timer.finished());
        timer.tick(Duration::from_millis(400));
        assert!(!timer.finished());
        assert!(!timer.just_finished());
        assert!((timer.fraction() - 0.4).abs() < 1e-5);

        timer.tick(Duration::from_millis(700));
        assert!(timer.finished());
        assert!(timer.just_finished());
        assert_eq!(timer.times_finished_this_tick(), 1);
        assert_eq!(timer.elapsed(), Duration::from_secs(1));

        timer.tick(Duration::from_millis(100));
        assert!(timer.finished());
        assert!(!timer.just_finished());
        assert_eq!(timer.times_finished_this_tick(), 0);

        timer.reset();
        assert!(!timer.finished());
        assert_eq!(timer.elapsed(), Duration::ZERO);
    }

    #[test]
    fn repeating_timer_counts_multi_completions_and_preserves_remainder() {
        let mut timer = Timer::new(Duration::from_millis(250), TimerMode::Repeating);
        timer.tick(Duration::from_millis(600));
        assert!(timer.finished());
        assert!(timer.just_finished());
        assert_eq!(timer.times_finished_this_tick(), 2);
        assert_eq!(timer.elapsed(), Duration::from_millis(100));

        timer.pause();
        timer.tick(Duration::from_secs(1));
        assert!(!timer.just_finished());
        assert_eq!(timer.elapsed(), Duration::from_millis(100));
    }

    #[test]
    fn zero_duration_timer_does_not_divide_by_zero() {
        let mut timer = Timer::new(Duration::ZERO, TimerMode::Repeating);
        assert_eq!(timer.fraction(), 1.0);
        timer.tick(Duration::from_millis(16));
        assert!(timer.just_finished());
        assert_eq!(timer.times_finished_this_tick(), 1);
    }

    #[test]
    fn repeating_timer_preserves_remainders_larger_than_u64_nanoseconds() {
        let period = Duration::from_secs(u64::MAX / 2);
        let remainder = period - Duration::from_nanos(1);
        let mut timer = Timer::new(period, TimerMode::Repeating);
        timer.tick(period + remainder);
        assert_eq!(timer.times_finished_this_tick(), 1);
        assert_eq!(timer.elapsed(), remainder);
        assert_eq!(timer.remaining(), Duration::from_nanos(1));
        timer.tick(Duration::from_nanos(1));
        assert_eq!(timer.times_finished_this_tick(), 1);
        assert_eq!(timer.elapsed(), Duration::ZERO);
    }

    #[test]
    fn stopwatch_tracks_and_pauses() {
        let mut watch = Stopwatch::new();
        watch.tick(Duration::from_millis(250));
        assert_eq!(watch.elapsed(), Duration::from_millis(250));
        watch.pause();
        watch.tick(Duration::from_secs(5));
        assert_eq!(watch.elapsed(), Duration::from_millis(250));
        watch.unpause();
        watch.tick(Duration::from_millis(750));
        assert_eq!(watch.elapsed(), Duration::from_secs(1));
        watch.reset();
        assert_eq!(watch.elapsed(), Duration::ZERO);
    }

    #[test]
    fn switching_repeating_timer_to_once_after_rollover_continues_remaining_duration() {
        let mut timer = Timer::from_seconds(1.0, TimerMode::Repeating);
        timer.tick(Duration::from_millis(1200));
        assert!(timer.finished());
        assert_eq!(timer.elapsed(), Duration::from_millis(200));

        timer.set_mode(TimerMode::Once);
        assert!(!timer.finished());
        assert_eq!(timer.remaining(), Duration::from_millis(800));
        timer.tick(Duration::from_millis(800));
        assert!(timer.finished());
        assert!(timer.just_finished());

        let max_timer = Timer::from_seconds(f32::MAX, TimerMode::Once);
        assert_eq!(max_timer.duration(), Duration::MAX);
    }
}
