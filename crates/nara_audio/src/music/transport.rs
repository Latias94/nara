use super::{MusicError as Error, MusicQuantization as Q, TempoDef};
#[derive(Debug, Clone, Copy)]
pub struct MusicTransport {
    pub sample_rate: u32,
    pub origin_frame: u64,
    pub tempo: TempoDef,
}
impl MusicTransport {
    pub fn new(sample_rate: u32, origin_frame: u64, tempo: TempoDef) -> Result<Self, Error> {
        if sample_rate == 0
            || tempo.bpm_numerator == 0
            || tempo.bpm_denominator == 0
            || tempo.beats_per_bar == 0
        {
            return Err(Error::InvalidTempo);
        }
        Ok(Self {
            sample_rate,
            origin_frame,
            tempo,
        })
    }
    fn scale(self) -> u128 {
        60 * self.sample_rate as u128 * self.tempo.bpm_denominator as u128
    }
    fn ratio(self, n: u128, d: u128) -> Result<u64, Error> {
        let frame = n
            .checked_add(d / 2)
            .and_then(|v| v.checked_div(d))
            .and_then(|v| u64::try_from(v).ok())
            .ok_or(Error::FrameOverflow)?;
        self.origin_frame
            .checked_add(frame)
            .ok_or(Error::FrameOverflow)
    }
    pub fn frame(self, beat: u64) -> Result<u64, Error> {
        self.ratio(
            self.scale()
                .checked_mul(beat as u128)
                .ok_or(Error::FrameOverflow)?,
            self.tempo.bpm_numerator as u128,
        )
    }
    pub fn beat(self, now: u64) -> u64 {
        self.index(now, 2).unwrap_or_default().min(u64::MAX as u128) as u64
    }
    // Greatest subdivision whose rounded position is at or before now.
    fn index(self, now: u64, half_beats: u128) -> Option<u128> {
        ((2 * now.saturating_sub(self.origin_frame) as u128 + 1) * self.tempo.bpm_numerator as u128)
            .checked_sub(1)?
            .checked_div(self.scale() * half_beats)
    }
    pub fn next(self, now: u64, q: Q) -> Result<u64, Error> {
        let bar = self.tempo.beats_per_bar as u128 * 2;
        let units = match q {
            Q::Immediate => return Ok(now),
            Q::NextBeat => 2,
            Q::NextHalfBar => bar / 2,
            Q::NextBar => bar,
            Q::NextBars(n) => bar * n as u128,
            Q::NextMarker(_) => return Err(Error::UnknownMarker),
        };
        if units == 0 {
            return Err(Error::InvalidTempo);
        }
        if now < self.origin_frame {
            return Ok(self.origin_frame);
        }
        let index = self.index(now, units).ok_or(Error::InvalidTempo)? + 1;
        self.ratio(
            index
                .checked_mul(self.scale() * units)
                .ok_or(Error::FrameOverflow)?,
            self.tempo.bpm_numerator as u128 * 2,
        )
    }
}
pub(super) fn scale(frame: u64, from: u32, to: u32) -> Result<u64, Error> {
    if from == 0 || to == 0 {
        return Err(Error::InvalidTempo);
    }
    u64::try_from((frame as u128 * to as u128 + from as u128 / 2) / from as u128)
        .map_err(|_| Error::FrameOverflow)
}
