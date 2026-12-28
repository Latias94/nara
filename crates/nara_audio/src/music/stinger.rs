use super::*;
use kira::Frame;
#[derive(Clone, Debug)]
pub struct MusicStinger {
    pub clip: Handle<AudioClip>,
    pub gain: f32,
}
pub(super) struct Stingers {
    clips: Vec<(AudioClip, f32)>,
    active: [Option<(usize, f64)>; 4],
}
impl Stingers {
    pub(super) fn new(def: &MusicScore, clips: &Assets<AudioClip>) -> Self {
        Self {
            clips: def
                .stingers
                .iter()
                .map(|s| (clips.get(s.clip).unwrap().clone(), s.gain))
                .collect(),
            active: [None; 4],
        }
    }
    pub(super) fn trigger(&mut self, id: usize) -> bool {
        if let Some(slot) = self.active.iter_mut().find(|v| v.is_none()) {
            *slot = Some((id, 0.));
            true
        } else {
            false
        }
    }
    pub(super) fn sample(&mut self, dt: f64) -> Frame {
        let mut out = Frame::ZERO;
        for item in &mut self.active {
            if let Some((id, phase)) = item {
                let (clip, gain) = &self.clips[*id];
                if let Some(sample) = clip.0.frames.get(*phase as usize) {
                    out += *sample * *gain;
                    *phase += dt * clip.sample_rate() as f64;
                } else {
                    *item = None;
                }
            }
        }
        out
    }
}
