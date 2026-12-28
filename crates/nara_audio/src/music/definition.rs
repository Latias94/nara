use super::*;
pub use crate::mix_asset::definitions::TempoDef;
#[derive(Clone, Copy, Debug)]
pub struct MusicMarker {
    pub id: u32,
    pub frame: u64,
}
/// A half-open looping range in source frames. State IDs index the deck mixes.
#[derive(Clone, Debug)]
pub struct MusicSegment {
    pub state: u32,
    pub sample_rate: u32,
    pub start_frame: u64,
    pub end_frame: u64,
    pub markers: Vec<MusicMarker>,
}
#[derive(Clone, Debug)]
pub struct MusicScore {
    pub tempo: TempoDef,
    pub initial_state: u32,
    pub segments: Vec<MusicSegment>,
    pub transitions: Vec<MusicRule>,
    pub default_transition: Option<MusicRule>,
    pub stingers: Vec<MusicStinger>,
}
impl MusicScore {
    pub fn transition(&self, from: u32, to: u32) -> Result<MusicRule, MusicError> {
        for key in [Some(from), None] {
            if let Some(rule) = self
                .transitions
                .iter()
                .find(|r| r.from == key && r.to == to)
            {
                return Ok(*rule);
            }
        }
        self.default_transition
            .map(|r| MusicRule { to, ..r })
            .ok_or(MusicError::NoTransition)
    }
    pub(super) fn validate(&self, deck: &MusicDeck) -> Result<(), MusicError> {
        let valid = |id: u32| (id as usize) < deck.states.len();
        if !valid(self.initial_state)
            || deck.voice.is_some()
            || deck.stems.len() > 32
            || deck.states.len() > 64
            || self.transitions.len() > 256
            || self.stingers.len() > 64
            || self.segments.len() > 128
            || self.stingers.iter().any(|s| !(0.0..=2.).contains(&s.gain))
        {
            return Err(MusicError::InvalidMix);
        }
        for (i, s) in self.segments.iter().enumerate() {
            if !valid(s.state)
                || s.sample_rate == 0
                || s.end_frame <= s.start_frame
                || s.markers.len() > 64
                || self.segments[..i].iter().any(|p| p.state == s.state)
                || s.markers.iter().enumerate().any(|(j, m)| {
                    !(s.start_frame..s.end_frame).contains(&m.frame)
                        || s.markers[..j].iter().any(|p| p.id == m.id)
                })
            {
                return Err(MusicError::InvalidMix);
            }
        }
        for (i, r) in self
            .transitions
            .iter()
            .chain(&self.default_transition)
            .enumerate()
        {
            if (i < self.transitions.len()
                && (!valid(r.to)
                    || r.from.is_some_and(|v| !valid(v))
                    || self.transitions[..i]
                        .iter()
                        .any(|p| (p.from, p.to) == (r.from, r.to))))
                || r.stinger.is_some_and(|s| s >= self.stingers.len())
                || r.quantize == MusicQuantization::NextBars(0)
            {
                return Err(MusicError::InvalidMix);
            }
        }
        Ok(())
    }
    pub(super) fn boundary(
        &self,
        t: MusicTransport,
        now: u64,
        state: u32,
        entered: u64,
        q: MusicQuantization,
    ) -> Result<u64, MusicError> {
        let MusicQuantization::NextMarker(id) = q else {
            return t.next(now, q);
        };
        let s = self
            .segments
            .iter()
            .find(|s| s.state == state)
            .ok_or(MusicError::UnknownMarker)?;
        let m = s
            .markers
            .iter()
            .find(|m| m.id == id)
            .ok_or(MusicError::UnknownMarker)?;
        let offset = m.frame - s.start_frame;
        let len = s.end_frame - s.start_frame;
        let now = now.saturating_sub(entered);
        // First source frame rounding strictly above the current output position.
        let threshold =
            ((2 * now as u128 + 1) * s.sample_rate as u128).div_ceil(2 * t.sample_rate as u128);
        let elapsed = u64::try_from(threshold).map_err(|_| MusicError::FrameOverflow)?;
        let mut marker = ((elapsed / len) * len)
            .checked_add(offset)
            .ok_or(MusicError::FrameOverflow)?;
        if marker < elapsed {
            marker = marker.checked_add(len).ok_or(MusicError::FrameOverflow)?;
        }
        entered
            .checked_add(transport::scale(marker, s.sample_rate, t.sample_rate)?)
            .ok_or(MusicError::FrameOverflow)
    }
}
