//! Presentation-only. Hosts publish completed simulation batches, including empty ticks.
mod cue;
mod ledger;
mod reconcile;
pub use cue::*;
pub use ledger::*;

// A cancellation can be reversed while the same voice is still rendering.
pub(crate) struct Correction {
    gain: f32,
    grace: u32,
    left: u32,
    fade: u32,
    cancel: bool,
}
impl Default for Correction {
    fn default() -> Self {
        Self {
            gain: 1.,
            grace: 0,
            left: 0,
            fade: 0,
            cancel: false,
        }
    }
}
impl Correction {
    pub(crate) const fn is_cancelling(&self) -> bool {
        self.cancel
    }
    pub(crate) fn set(&mut self, update: Option<(u32, u32)>) {
        self.cancel = update.is_some();
        if let Some((grace, fade)) = update {
            self.grace = grace;
            self.fade = fade;
        } else {
            self.grace = 0;
        }
        self.left = self.fade;
    }
    pub(crate) fn apply(&mut self, out: &mut [kira::Frame]) -> bool {
        if !self.cancel && self.left == 0 {
            return false;
        }
        let target = if self.cancel { 0. } else { 1. };
        for sample in out {
            if self.grace > 0 {
                self.grace -= 1;
                continue;
            }
            if self.left > 0 {
                self.gain += (target - self.gain) / self.left as f32;
                self.left -= 1;
            } else {
                self.gain = target;
            }
            *sample *= self.gain;
        }
        self.cancel && self.grace == 0 && self.left == 0
    }
}
