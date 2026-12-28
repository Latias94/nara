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
    /// Optional source-frame loop after the initial lead-in.
    pub loop_range: Option<std::ops::Range<u64>>,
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
impl MusicSegment {
    pub(super) fn range(&self) -> std::ops::Range<u64> {
        self.loop_range
            .clone()
            .unwrap_or(self.start_frame..self.end_frame)
    }
    pub(super) fn phase(&self, elapsed: u64, output_rate: u32) -> f64 {
        let range = self.range();
        let frames = elapsed as u128 * self.sample_rate as u128;
        let rate = output_rate as u128;
        let end = (range.end - self.start_frame) as u128 * rate;
        let position = if frames < end {
            self.start_frame as u128 * rate + frames
        } else {
            range.start as u128 * rate + (frames - end) % ((range.end - range.start) as u128 * rate)
        };
        position as f64 / rate as f64 / self.sample_rate as f64
    }
}
impl MusicScore {
    /// State and marker IDs follow their indices in the validated NAMX definition.
    /// Supply resident stingers in definition order. Games can customize the default
    /// next-bar policy and assign entry stingers before starting the director.
    pub fn from_definition(
        def: &crate::MusicDirectorDef,
        source_rate: u32,
        output_rate: u32,
        stingers: Vec<MusicStinger>,
    ) -> Result<Self, MusicError> {
        if source_rate == 0
            || output_rate == 0
            || stingers.len() != def.stingers.len()
            || def
                .stingers
                .iter()
                .any(|s| s.mode != crate::MusicSourceMode::Resident)
        {
            return Err(MusicError::InvalidMix);
        }
        let id = |name: &str| {
            def.states
                .iter()
                .position(|s| s.name == name)
                .map(|i| i as u32)
                .ok_or(MusicError::UnknownState)
        };
        let mut segments = Vec::new();
        for (i, state) in def.states.iter().enumerate() {
            let s = def
                .segments
                .iter()
                .find(|s| s.name == state.segment)
                .ok_or(MusicError::InvalidMix)?;
            let loop_range = match (s.loop_start, s.loop_end) {
                (None, None) => None,
                (Some(a), Some(b)) if a >= s.start_frame && a < b && b <= s.end_frame => Some(a..b),
                _ => return Err(MusicError::InvalidMix),
            };
            segments.push(MusicSegment {
                state: i as u32,
                sample_rate: source_rate,
                start_frame: s.start_frame,
                end_frame: s.end_frame,
                loop_range,
                markers: s
                    .markers
                    .iter()
                    .enumerate()
                    .map(|(i, m)| MusicMarker {
                        id: i as u32,
                        frame: m.frame,
                    })
                    .collect(),
            });
        }
        let mut transitions = Vec::new();
        for r in &def.transitions {
            transitions.push(MusicRule {
                from: Some(id(&r.from)?),
                to: id(&r.to)?,
                quantize: MusicQuantization::NextBar,
                fade_frames: (r.fade_ms * output_rate as f32 / 1000.).round() as u32,
                stinger: None,
            });
        }
        Ok(Self {
            tempo: def.tempo,
            initial_state: id(&def.initial_state)?,
            segments,
            transitions,
            default_transition: None,
            stingers,
        })
    }
    pub(super) fn segment(&self, state: u32) -> Option<&MusicSegment> {
        self.segments.iter().find(|s| s.state == state)
    }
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
                || s.loop_range
                    .as_ref()
                    .is_some_and(|r| r.start < s.start_frame || r.is_empty() || r.end > s.end_frame)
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
        let range = s.range();
        if m.frame >= range.end {
            return Err(MusicError::UnknownMarker);
        }
        let len = range.end - range.start;
        let now = now.saturating_sub(entered);
        // First source frame rounding strictly above the current output position.
        let threshold =
            ((2 * now as u128 + 1) * s.sample_rate as u128).div_ceil(2 * t.sample_rate as u128);
        let elapsed = u64::try_from(threshold).map_err(|_| MusicError::FrameOverflow)?;
        let marker = if offset >= elapsed {
            offset
        } else {
            if m.frame < range.start {
                return Err(MusicError::UnknownMarker);
            }
            let cycles = (elapsed - offset).div_ceil(len);
            offset
                .checked_add(cycles.checked_mul(len).ok_or(MusicError::FrameOverflow)?)
                .ok_or(MusicError::FrameOverflow)?
        };
        entered
            .checked_add(transport::scale(marker, s.sample_rate, t.sample_rate)?)
            .ok_or(MusicError::FrameOverflow)
    }
}
