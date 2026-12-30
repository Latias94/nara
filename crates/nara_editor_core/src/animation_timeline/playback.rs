//! Exact time conversion, playhead and runtime sampling.
use super::*;

const NS_PER_SECOND: i128 = 1_000_000_000;

#[must_use]
pub fn ns_to_tick(ns: u64) -> Tick {
    let ticks =
        (i128::from(ns) * i128::from(FLICKS_PER_SECOND) + NS_PER_SECOND / 2) / NS_PER_SECOND;
    Tick::new(ticks.min(i128::from(i64::MAX)) as i64)
}

#[must_use]
pub fn tick_to_ns(tick: Tick) -> u64 {
    let rate = i128::from(FLICKS_PER_SECOND);
    ((i128::from(tick.as_i64().max(0)) * NS_PER_SECOND + rate / 2) / rate) as u64
}

#[must_use]
pub fn tick(time: Duration) -> Tick {
    ns_to_tick(u64::try_from(time.as_nanos()).unwrap_or(u64::MAX))
}

pub(super) fn millis(time: Duration) -> u64 {
    time.as_millis() as u64
}

pub(super) fn check_time(time: Duration) -> Result<()> {
    if time > Duration::from_nanos(tick_to_ns(Tick::new(i64::MAX))) {
        return Err(Error::TimeOverflow);
    }
    Ok(())
}

impl AnimationTimelineSession {
    #[must_use]
    pub fn playhead_ms(&self) -> u64 {
        millis(self.playhead)
    }

    #[must_use]
    pub fn playhead(&self) -> Duration {
        self.playhead
    }

    #[must_use]
    pub fn duration_ms(&self) -> u64 {
        millis(self.current.duration())
    }

    #[must_use]
    pub fn mode(&self) -> PropertyPlaybackMode {
        self.current.mode()
    }

    /// The runtime sampler consumes elapsed time, including loop and return legs.
    pub fn sample(&self, track_index: usize, elapsed: Duration) -> Result<KeyframeValue> {
        Ok(self
            .track(track_index)?
            .sample(self.current.sample_time(elapsed))
            .into_owned())
    }

    pub(super) fn seek(&mut self, time: Duration) -> bool {
        let next = time.min(self.current.duration());
        std::mem::replace(&mut self.playhead, next) != next
    }
}
