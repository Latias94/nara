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
    displayed_until: Option<i128>,
    // Predicted host boundary and the actual queued media timestamp.
    next_presentation: Option<(i128, MediaTime)>,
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
            next_presentation: None,
            large: None,
        }
    }
    /// Advance the precise clock. At an exact frame boundary, return the queued
    /// media timestamp for scheduling. The accumulated time stays in position.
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
                let audible = s
                    .source_position
                    .saturating_sub(s.output_latency.unwrap_or_default());
                self.position = MediaTime(i64::try_from(audible.as_micros()).ok()?);
                self.remainder_ns = audible.subsec_nanos() % 1000;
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
        if let Some((at, pts)) = self.next_presentation
            && self.position_ns() == at
        {
            return Some(pts);
        }
        Some(self.position)
    }
    pub(crate) fn position_ns(&self) -> i128 {
        i128::from(self.position.0) * 1000 + i128::from(self.remainder_ns)
    }
    pub(crate) fn displayed(
        &mut self,
        pts: MediaTime,
        duration: Duration,
        next: Option<MediaTime>,
    ) -> i128 {
        // Carry only the phase of contiguous spans. Preserve the original
        // packet timestamp even when presentation straddles a microsecond.
        let media_start = i128::from(pts.0) * 1000;
        let span = duration.as_nanos() as i128;
        let contiguous = self
            .next_presentation
            .is_some_and(|(_, expected)| expected == pts);
        let start = self
            .displayed_until
            .filter(|end| contiguous || end.abs_diff(media_start) < 1000)
            .unwrap_or(media_start);
        let end = start + span;
        self.next_presentation = next
            .filter(|next| {
                let delta = (i128::from(next.0) - i128::from(pts.0)) * 1000;
                delta > 0 && delta.abs_diff(span) < 1000
            })
            .map(|next| (self.position_ns() + span, next));
        self.displayed_until = Some(end);
        self.large = None;
        end
    }
    pub fn decide(&mut self, pts: MediaTime, duration: Duration, now: Duration) -> SyncAction {
        if self.mode == MediaClockMode::AudioMaster && !self.audio_ready {
            return SyncAction::Hold;
        }
        let d = pts.0.saturating_sub(self.position.0);
        if d > 20_000
            && self
                .displayed_until
                .is_some_and(|end| self.position_ns() < end)
        {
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
