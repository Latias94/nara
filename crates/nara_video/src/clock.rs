use super::*;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaClockMode {
    AudioMaster,
    Monotonic,
    GameScaled,
}
#[derive(Clone, Copy, Debug)]
pub struct AudioClockSample {
    pub generation: StreamGeneration,
    pub audio_epoch: u64,
    pub source_position: Duration,
    pub output_latency: Option<Duration>,
    pub running: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncAction {
    Present,
    NudgeForward,
    NudgeBack,
    Drop,
    Hold,
    Resync,
}
/// Presentation-only instruction. The simulation owns the authoritative tick.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CutsceneSyncCue {
    pub sequence: u64,
    pub start_tick: u64,
    pub offset: MediaTime,
}
impl CutsceneSyncCue {
    pub fn at(self, tick: u64, ticks_per_second: std::num::NonZeroU32) -> MediaTime {
        MediaTime(
            (i128::from(self.offset.0)
                + i128::from(tick.saturating_sub(self.start_tick)) * 1_000_000
                    / i128::from(ticks_per_second.get()))
            .min(i64::MAX as i128) as i64,
        )
    }
}
#[derive(Debug)]
pub struct MediaClock {
    pub mode: MediaClockMode,
    pub position: MediaTime,
    generation: StreamGeneration,
    audio_epoch: u64,
    audio_ready: bool,
    remainder_ns: u32,
    displayed_until: Option<MediaTime>,
    next_boundary: Option<(MediaTime, MediaTime)>,
    large: Option<(Duration, Duration, u32, bool)>,
}
impl MediaClock {
    pub fn generation(&self) -> StreamGeneration {
        self.generation
    }
    pub fn new(
        mode: MediaClockMode,
        generation: StreamGeneration,
        audio_epoch: u64,
        position: MediaTime,
    ) -> Self {
        Self {
            mode,
            position,
            generation,
            audio_epoch,
            audio_ready: false,
            remainder_ns: 0,
            displayed_until: None,
            next_boundary: None,
            large: None,
        }
    }
    pub fn advance(
        &mut self,
        elapsed: Duration,
        game: Duration,
        audio: Option<AudioClockSample>,
    ) -> Option<MediaTime> {
        self.audio_ready = false;
        let delta = match self.mode {
            MediaClockMode::AudioMaster => {
                let Some(s) = audio.filter(|s| {
                    s.running
                        && s.generation == self.generation
                        && s.audio_epoch == self.audio_epoch
                }) else {
                    self.large = None;
                    return None;
                };
                self.position = MediaTime(
                    i64::try_from(
                        s.source_position
                            .saturating_sub(s.output_latency.unwrap_or_default())
                            .as_micros(),
                    )
                    .ok()?,
                );
                self.remainder_ns = 0;
                self.audio_ready = true;
                return Some(self.position);
            }
            MediaClockMode::Monotonic => elapsed,
            MediaClockMode::GameScaled => game,
        };
        let nanos = delta.as_nanos() + u128::from(self.remainder_ns);
        self.position.0 = self
            .position
            .0
            .saturating_add(i64::try_from(nanos / 1000).ok()?);
        self.remainder_ns = (nanos % 1000) as u32;
        Some(self.position)
    }
    /// Adjacent packets can encode the next PTS by truncating a fractional
    /// frame span. Restore its carry only at the exact predicted clock boundary.
    pub(crate) fn presentation_pts(&self, pts: MediaTime) -> MediaTime {
        match self.next_boundary {
            Some((truncated, exact)) if pts == truncated && exact == self.position => exact,
            _ => pts,
        }
    }
    pub(crate) fn displayed(&mut self, pts: MediaTime, duration: Duration) {
        self.next_boundary = None;
        if pts == self.position && self.mode != MediaClockMode::AudioMaster {
            let span = duration.as_nanos();
            let end =
                |us: u128| MediaTime(pts.0.saturating_add(i64::try_from(us).unwrap_or(i64::MAX)));
            self.next_boundary = Some((
                end(span / 1000),
                end((span + u128::from(self.remainder_ns)) / 1000),
            ));
        }
        let span = i64::try_from(duration.as_nanos().div_ceil(1000)).unwrap_or(i64::MAX);
        self.displayed_until = Some(MediaTime(pts.0.saturating_add(span)));
        self.large = None;
    }
    pub(crate) fn deadline(&self) -> Option<MediaTime> {
        self.displayed_until
    }
    pub fn decide(&mut self, pts: MediaTime, duration: Duration, now: Duration) -> SyncAction {
        if self.mode == MediaClockMode::AudioMaster && !self.audio_ready {
            return SyncAction::Hold;
        }
        let d = pts.0.saturating_sub(self.position.0);
        if d > 20_000 && self.displayed_until.is_some_and(|end| self.position < end) {
            self.large = None;
            return SyncAction::Hold;
        }
        let abs = d.unsigned_abs();
        let late = d < 0;
        if abs <= 100_000 || (late && u128::from(abs) < duration.as_micros()) {
            self.large = None;
            if abs <= 20_000 || (late && u128::from(abs) < duration.as_micros()) {
                return SyncAction::Present;
            }
            if abs <= 50_000 {
                return if late {
                    SyncAction::NudgeForward
                } else {
                    SyncAction::NudgeBack
                };
            }
        } else {
            // Dropping several expired frames in one presentation is one clock sample.
            let (start, last, n, sign) = self.large.get_or_insert((now, now, 1, late));
            if *sign != late || now < *last {
                (*start, *last, *n, *sign) = (now, now, 1, late);
            } else if now != *last {
                *last = now;
                *n = n.saturating_add(1);
            }
            if *n >= 3 && now.saturating_sub(*start) >= Duration::from_millis(250) {
                self.large = None;
                return SyncAction::Resync;
            }
        }
        if late {
            SyncAction::Drop
        } else {
            SyncAction::Hold
        }
    }
}
