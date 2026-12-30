//! The simulation unit is one nanosecond. Only authored input and published seconds
//! cross the float boundary. No elapsed or fractional time is integrated in floats.
use super::{
    ClockStep, Cursor, Seek, TimelineAsset, TimelineLoopMode as Mode,
    TimelinePlaybackError as Error, TimelinePlayer, TimelineTrack, clock::is_marker,
};
use std::{num::NonZeroU32, time::Duration};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimelineSeek {
    Silent,
    Eventful,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FixedTimelineCursor {
    pub nanos: u64,
    /// Magnitude of the signed sub-nanosecond offset from nanos, in units of 1 / denominator.
    pub remainder: u32,
    pub denominator: u32,
    /// True when the fractional position is below the last whole nanosecond.
    pub remainder_negative: bool,
    /// Direction of the next advance at the current playback rate.
    pub forward: bool,
    /// Wraps for Loop, reflections for PingPong.
    pub repeats: u64,
    pub(super) step: u64,
}

impl TimelinePlayer {
    /// Use a new incarnation when reusing a stable source for a new spawn.
    #[must_use]
    pub const fn new_fixed(timeline: nara_asset::Handle<TimelineAsset>, incarnation: u32) -> Self {
        let mut player = Self::new(timeline);
        player.clock = nara_app::SimClock::Fixed;
        player.incarnation = incarnation;
        player
    }

    #[must_use]
    pub fn fixed_cursor(&self) -> Option<FixedTimelineCursor> {
        self.fixed
    }

    /// Set an exact ratio. A later edit to speed selects automatic conversion again.
    pub fn set_fixed_rate(&mut self, numerator: i32, denominator: NonZeroU32) {
        self.speed = numerator as f32 / denominator.get() as f32;
        self.rate = Some((numerator, denominator.get()));
        self.sampling = false;
    }

    pub fn seek_to(&mut self, seconds: impl Into<f64>, mode: TimelineSeek) {
        self.seek(seconds, mode == TimelineSeek::Eventful);
    }

    fn ratio(&self) -> Result<(i32, u32), Error> {
        if let Some((n, d)) = self.rate
            && n as f32 / d as f32 == self.speed
        {
            return Ok((n, d));
        }
        // Prefer the simplest small rational that round-trips to the authored f32.
        // Otherwise use the exact binary ratio if it fits the supported range.
        for d in (1..=64).chain((7..=31).map(|shift| 1u32 << shift)) {
            let n = (f64::from(self.speed) * f64::from(d)).round();
            if n < f64::from(i32::MIN) || n > f64::from(i32::MAX) {
                break;
            }
            if (n / f64::from(d)) as f32 == self.speed {
                return Ok((n as i32, d));
            }
        }
        Err(Error::FixedClockOverflow)
    }
}

/// Snap a timestamp within one f32 relative epsilon of a tick to that tick
/// (nearest, ties up). Preserve sub-tick keys and multi-loop steps by rounding
/// other timestamps to the nearest nanosecond. The map is monotone.
fn quantize(seconds: f64, step: u64) -> u64 {
    let ns = (seconds * 1e9).round() as u64;
    let rem = ns % step;
    let nearest = if rem < step - rem {
        ns - rem
    } else {
        ns.saturating_add(step - rem)
    };
    if ns.abs_diff(nearest) <= (ns >> 23) {
        nearest
    } else {
        ns
    }
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

impl FixedTimelineCursor {
    // Accumulate in world-time direction, accounting for ping-pong reflections.
    // The product fits i128 (64 elapsed bits + 31 rate bits + 32 scale bits,
    // with room for the old sub-nanosecond offset).
    fn advance_fraction(
        &mut self,
        delta: u64,
        num: i32,
        den: u32,
        forward: bool,
    ) -> Result<u64, Error> {
        let old = u64::from(self.denominator);
        let den = u64::from(den);
        let common = old / gcd(old, den) * den;
        let carry = i128::from(self.remainder) * i128::from(common / old);
        let travel = i128::from(delta) * i128::from(num.unsigned_abs()) * i128::from(common / den);
        let signed = if forward { travel } else { -travel }
            + if self.remainder_negative {
                -carry
            } else {
                carry
            };
        let distance = u64::try_from(signed.unsigned_abs() / u128::from(common))
            .map_err(|_| Error::FixedClockOverflow)?;
        let rest = signed % i128::from(common);
        self.remainder_negative = rest < 0;
        let magnitude = rest.unsigned_abs() as u64;
        // Preserve the rate's units where possible. Reject an unrepresentable
        // fraction atomically instead of dropping it on a denominator change.
        let divisor = gcd(magnitude, common / den);
        let divisor = if u32::try_from(common / divisor).is_ok() {
            divisor
        } else {
            gcd(magnitude, common)
        };
        self.denominator =
            u32::try_from(common / divisor).map_err(|_| Error::FixedClockOverflow)?;
        self.remainder = (magnitude / divisor) as u32;
        Ok(distance)
    }

    pub(super) fn key(self, seconds: f32) -> u64 {
        quantize(f64::from(seconds), self.step)
    }
    pub(super) fn active(self, intervals: &[crate::timeline::ActivationInterval]) -> bool {
        let end = intervals.partition_point(|i| self.key(i.start_secs) <= self.nanos);
        end != 0 && self.nanos < self.key(intervals[end - 1].end_secs)
    }
    pub(super) fn encode(self, out: &mut nara_app::FixedBytes<'_>) {
        out.u64(self.nanos);
        out.u64(self.step);
        out.u64(self.remainder.into());
        out.u64(self.denominator.into());
        out.flag(self.remainder_negative);
        out.flag(self.forward);
        out.u64(self.repeats);
    }
}

pub(super) fn validate(asset: &TimelineAsset, step: u64) -> Result<(), Error> {
    let q = |t: f32| quantize(f64::from(t), step);
    if q(asset.duration()) == u64::MAX {
        return Err(Error::FixedClockOverflow);
    }
    if asset.duration() > 0.0 && q(asset.duration()) == 0 {
        return Err(Error::CollapsedDuration);
    }
    for (track, data) in asset.tracks().iter().enumerate() {
        let collapsed = match data {
            TimelineTrack::Property { keyframes, .. } => keyframes
                .windows(2)
                .any(|k| q(k[0].time_secs) >= q(k[1].time_secs)),
            TimelineTrack::Activation { intervals, .. } => {
                intervals.iter().any(|i| q(i.start_secs) >= q(i.end_secs))
                    || intervals.windows(2).any(|i| {
                        i[0].end_secs < i[1].start_secs && q(i[0].end_secs) == q(i[1].start_secs)
                    })
            }
            _ => false,
        };
        if collapsed {
            return Err(Error::CollapsedTrack { track });
        }
    }
    Ok(())
}

pub(super) fn plan(
    player: &TimelinePlayer,
    asset: &TimelineAsset,
    delta: Duration,
    seek: Option<Seek>,
    same_asset: bool,
) -> Result<(ClockStep, Option<FixedTimelineCursor>), Error> {
    let elapsed = u64::try_from(delta.as_nanos())
        .ok()
        .filter(|&s| s != 0)
        .ok_or(Error::FixedClockOverflow)?;
    // Bind the authored key grid once per playback. Later drives may advance
    // any number of nanoseconds without moving already-crossed markers.
    let step = player.fixed.map_or(elapsed, |cursor| cursor.step);
    if !same_asset || player.fixed.is_none() {
        validate(asset, step)?;
    }
    let q = |s| quantize(s, step);
    let end = f64::from(asset.duration());
    let duration = q(end);
    let (num, den) = player.ratio()?;
    let mut cursor = player.cursor.unwrap_or_else(|| {
        Cursor::new(if seek.is_some() {
            player.position_secs()
        } else if num < 0 {
            end
        } else {
            0.
        })
    });
    let mut fixed = player.fixed.unwrap_or(FixedTimelineCursor {
        nanos: q(cursor.time),
        step,
        remainder: 0,
        denominator: den,
        remainder_negative: false,
        forward: num >= 0,
        repeats: 0,
    });
    fixed.nanos = fixed.nanos.min(duration);
    let index = &asset.events;
    let mut result = ClockStep::new(cursor);
    let initial = if player.cursor.is_none() && seek.is_none_or(|s| s.fire_events) {
        result.extend(index.at(fixed.nanos, q).iter().copied().filter(is_marker))?;
        Some(fixed)
    } else {
        None
    };
    if let Some(seek) = seek {
        let target = q(seek.time.clamp(0., end));
        if seek.fire_events {
            result.cross_by(index, fixed.nanos, target, q)?;
        }
        fixed.nanos = target;
        fixed.remainder = 0;
        fixed.remainder_negative = false;
        fixed.denominator = den;
    } else if player.state == super::TimelinePlaybackState::Paused {
        // Rebind a replaced asset at the committed pose without advancing.
    } else if duration == 0 {
        result.finished = true;
    } else {
        let mode = player.loop_mode;
        let mut forward = (num >= 0) == (mode != Mode::PingPong || cursor.ping_forward);
        let mut distance = fixed.advance_fraction(elapsed, num, den, forward)?;
        while distance > 0 {
            let boundary = if forward { duration } else { 0 };
            let remaining = fixed.nanos.abs_diff(boundary);
            let take = remaining.min(distance);
            let next = if forward {
                fixed.nanos + take
            } else {
                fixed.nanos - take
            };
            result.cross_by(index, fixed.nanos, next, q)?;
            fixed.nanos = next;
            distance -= take;
            if take < remaining {
                break;
            }
            if mode == Mode::Once {
                result.finished = true;
                break;
            }
            // Skip entire event-free periods without iterative work or loss of parity.
            let skip = if index.is_empty() {
                distance / duration
            } else {
                0
            };
            distance -= skip * duration;
            fixed.repeats = fixed
                .repeats
                .checked_add(1)
                .and_then(|v| v.checked_add(skip))
                .ok_or(Error::FixedClockOverflow)?;
            if mode == Mode::Loop {
                fixed.nanos = duration - boundary;
                result.wrap_by(index, forward, end, q)?;
            } else if skip % 2 == 0 {
                cursor.ping_forward = !cursor.ping_forward;
                forward = !forward;
                if fixed.remainder != 0 {
                    fixed.remainder_negative = !fixed.remainder_negative;
                }
            } else {
                fixed.nanos = duration - boundary;
            }
        }
    }
    fixed.forward = (num >= 0) == (player.loop_mode != Mode::PingPong || cursor.ping_forward);
    cursor.seek(Duration::from_nanos(fixed.nanos).as_secs_f64());
    result.cursor = cursor;
    result.fixed = Some(fixed);
    Ok((result, initial))
}
