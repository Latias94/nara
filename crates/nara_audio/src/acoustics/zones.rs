/// Per-route envelope. A new send generation never inherits a previous return.
#[derive(Clone, Copy)]
pub struct ZoneBlend<const N: usize> {
    gains: [f32; N],
    revisions: [u64; N],
}
impl<const N: usize> ZoneBlend<N> {
    pub fn advance(&mut self, targets: [(u64, f32); N], seconds: f32, limit: usize) -> [f32; N] {
        for (i, (revision, level)) in targets.iter().copied().enumerate() {
            let goal = if level.is_finite() {
                level.clamp(0., 1.)
            } else {
                0.
            };
            if goal > 0. && revision != self.revisions[i] {
                self.gains[i] = 0.;
                self.revisions[i] = revision;
            }
            let delta = goal - self.gains[i];
            let duration = if delta > 0. { 0.040 } else { 0.120 };
            self.gains[i] += delta.clamp(-seconds.max(0.) / duration, seconds.max(0.) / duration);
        }
        let mut ranked: [usize; N] = std::array::from_fn(|i| i);
        ranked.sort_unstable_by(|&a, &b| self.gains[b].total_cmp(&self.gains[a]).then(a.cmp(&b)));
        for &i in ranked.iter().skip(limit) {
            self.gains[i] = 0.;
        }
        let total = self.gains.iter().sum::<f32>().max(1.);
        // Keep the ramp independent of the output gain cap.
        self.gains.map(|gain| (gain / total).clamp(0., 1.))
    }
    pub(crate) fn revision(&self, i: usize) -> u64 {
        self.revisions[i]
    }
}
impl<const N: usize> Default for ZoneBlend<N> {
    fn default() -> Self {
        Self {
            gains: [0.; N],
            revisions: [0; N],
        }
    }
}
