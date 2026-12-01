use super::super::{AnimationGraphError, LayerMode, RootMotionDelta, definition::MAX_DEPTH};

#[derive(Clone, Copy)]
pub(in crate::animation::graph) struct Motion {
    delta: RootMotionDelta,
    masks: Masks,
}

impl Motion {
    pub(in crate::animation::graph) fn delta(self) -> RootMotionDelta {
        debug_assert_eq!(self.masks.len, 0);
        self.delta
    }
}

#[derive(Clone, Copy)]
struct Masks {
    start: usize,
    len: usize,
}

#[derive(Default)]
pub(in crate::animation::graph) struct MotionScratch {
    // Each motion holds the joint coverage of every suffix of its active mask stack.
    weights: Vec<f64>,
}

impl MotionScratch {
    pub(in crate::animation::graph) fn clear(&mut self) {
        self.weights.clear();
    }

    pub(in crate::animation::graph) fn sample(
        &mut self,
        delta: RootMotionDelta,
        weights: impl DoubleEndedIterator<Item = f64>,
    ) -> Motion {
        let start = self.weights.len();
        self.weights
            .extend(weights.rev().scan(1.0, |product, weight| {
                *product *= weight;
                Some(*product)
            }));
        self.weights[start..].reverse();
        Motion {
            delta,
            masks: Masks {
                start,
                len: self.weights.len() - start,
            },
        }
    }

    pub(in crate::animation::graph) fn layer(
        &mut self,
        base: Option<Motion>,
        upper: Motion,
        mode: LayerMode,
        weight: f64,
        local_mask: bool,
    ) -> Result<Option<Motion>, AnimationGraphError> {
        let len = upper.masks.len - usize::from(local_mask);
        // The local mask decides how much lower motion to keep. Enclosing masks only
        // affect the contributions that make it out of this layer.
        let local_coverage = self.coverage(Some(upper), len, upper.masks.len);
        let opacity = weight * local_coverage;
        if opacity == 0.0 {
            return Ok(base);
        }
        let mut weights = [0.0; MAX_DEPTH];
        let weights = &mut weights[..len];
        let Some(base) = base else {
            // With no lower track, blend from identity here and pass the enclosing coverage on.
            for (index, coverage) in weights.iter_mut().enumerate() {
                *coverage = (self.coverage(Some(upper), index, upper.masks.len) / local_coverage)
                    .clamp(0.0, 1.0);
            }
            return self
                .store(scale(upper.delta, opacity, 1.0), weights)
                .map(Some);
        };
        let coverages = |index| {
            let lower = self.coverage(Some(base), index, len);
            let upper = weight * self.coverage(Some(upper), index, upper.masks.len);
            match mode {
                LayerMode::Additive => (lower, upper, lower.max(upper)),
                LayerMode::Override => {
                    let lower = lower * (1.0 - opacity);
                    (lower, upper, lower + upper)
                }
            }
        };
        let (lower_weight, upper_weight, total) = coverages(0);
        let delta = match mode {
            LayerMode::Additive => {
                scale(base.delta, lower_weight, total).then(scale(upper.delta, upper_weight, total))
            }
            LayerMode::Override => mix(base.delta, upper.delta, ratio(upper_weight, total)),
        };
        for (index, coverage) in weights.iter_mut().enumerate() {
            *coverage = coverages(index).2.min(1.0);
        }
        self.store(delta, weights).map(Some)
    }

    pub(in crate::animation::graph) fn join(
        &mut self,
        first: Option<Motion>,
        second: Option<Motion>,
    ) -> Result<Option<Motion>, AnimationGraphError> {
        let (Some(first), Some(second)) = (first, second) else {
            return Ok(first.or(second));
        };
        let len = first.masks.len;
        let a = self.coverage(Some(first), 0, len);
        let b = self.coverage(Some(second), 0, len);
        let total = a.max(b);
        // The intervals are sequential. Keep enough coverage to compose both displacements.
        let delta = scale(first.delta, a, total).then(scale(second.delta, b, total));
        let mut weights = [0.0; MAX_DEPTH];
        for (index, dst) in weights[..len].iter_mut().enumerate() {
            *dst =
                self.coverage(Some(first), index, len)
                    .max(self.coverage(Some(second), index, len));
        }
        self.store(delta, &weights[..len]).map(Some)
    }

    fn coverage(&self, motion: Option<Motion>, index: usize, len: usize) -> f64 {
        match motion {
            Some(motion) if index < motion.masks.len => self.weights[motion.masks.start + index],
            Some(_) => 1.0,
            None => f64::from(len == 0),
        }
    }

    fn store(
        &mut self,
        delta: RootMotionDelta,
        weights: &[f64],
    ) -> Result<Motion, AnimationGraphError> {
        if !delta.translation.is_finite() || !delta.rotation.is_finite() {
            return Err(AnimationGraphError::NonFiniteSample);
        }
        let start = self.weights.len();
        self.weights.extend_from_slice(weights);
        Ok(Motion {
            delta,
            masks: Masks {
                start,
                len: weights.len(),
            },
        })
    }
}

pub(in crate::animation::graph) struct MotionBlend {
    delta: RootMotionDelta,
    total: f64,
    tracked: f64,
    covered: f64,
    weights: [f64; MAX_DEPTH],
    len: usize,
}

impl MotionBlend {
    pub(in crate::animation::graph) fn new(len: usize) -> Self {
        Self {
            delta: RootMotionDelta::IDENTITY,
            total: 0.0,
            tracked: 0.0,
            covered: 0.0,
            weights: [0.0; MAX_DEPTH],
            len,
        }
    }

    pub(in crate::animation::graph) fn add(
        &mut self,
        motion: Option<Motion>,
        weight: f64,
        scratch: &MotionScratch,
    ) {
        if weight <= 0.0 {
            return;
        }
        self.total += weight;
        if motion.is_some() {
            self.tracked += weight;
        }
        for (index, covered) in self.weights[..self.len].iter_mut().enumerate() {
            *covered += weight * scratch.coverage(motion, index, self.len);
        }
        let covered = weight * scratch.coverage(motion, 0, self.len);
        if covered > 0.0 {
            self.covered += covered;
            let delta = motion.map_or(RootMotionDelta::IDENTITY, |motion| motion.delta);
            self.delta = mix(self.delta, delta, covered / self.covered);
        }
    }

    pub(in crate::animation::graph) fn finish(
        mut self,
        scratch: &mut MotionScratch,
    ) -> Result<Option<Motion>, AnimationGraphError> {
        if self.tracked == 0.0 {
            return Ok(None);
        }
        let weights = &mut self.weights[..self.len];
        for weight in &mut *weights {
            *weight = (*weight / self.tracked).clamp(0.0, 1.0);
        }
        if self.len > 0 {
            // Missing tracks mix toward identity without reducing a layer's mask. Tracks
            // explicitly rejected by a mask contribute zero coverage to that average.
            self.delta = scale(self.delta, self.tracked, self.total);
        }
        scratch.store(self.delta, weights).map(Some)
    }
}

fn ratio(part: f64, total: f64) -> f64 {
    if total > 0.0 { part / total } else { 0.0 }
}

fn scale(delta: RootMotionDelta, part: f64, total: f64) -> RootMotionDelta {
    if part == 0.0 {
        RootMotionDelta::IDENTITY
    } else if part == total {
        delta
    } else {
        mix(RootMotionDelta::IDENTITY, delta, ratio(part, total))
    }
}

fn mix(a: RootMotionDelta, b: RootMotionDelta, progress: f64) -> RootMotionDelta {
    RootMotionDelta {
        translation: a
            .translation
            .as_dvec3()
            .lerp(b.translation.as_dvec3(), progress)
            .as_vec3(),
        rotation: a.rotation.slerp(b.rotation, progress as f32).normalize(),
    }
}
