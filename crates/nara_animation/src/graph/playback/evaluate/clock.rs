use std::time::Duration;

use super::{EvalError, Evaluation, Node, NodeState};
use crate::{PropertyPlaybackMode, graph::BlendTimeSync};

impl Evaluation<'_, '_> {
    pub(super) fn clock_node(&self, mut slot: usize) -> usize {
        loop {
            match &self.data.nodes[slot].kind {
                Node::Layer { base, .. } => slot = *base,
                Node::Machine(machine) => {
                    // Sampling still owns the request and commits it with the pose.
                    let current =
                        if let Some(&(_, target, _, _)) = self.scratch.navigation.get(&slot) {
                            target
                        } else {
                            match &self.scratch.nodes[slot] {
                                NodeState::Machine(state) => state.current,
                                _ => machine.initial,
                            }
                        };
                    slot = machine.states[current].node;
                }
                _ => return slot,
            }
        }
    }

    pub(super) fn cycle_duration(&mut self, slot: usize) -> Result<Option<Duration>, EvalError> {
        match &self.data.nodes[slot].kind {
            Node::Clip(node) => {
                let clip = self.clip(node.clip)?;
                let length = duration_cycle_length(clip.duration, node.mode.unwrap_or(clip.mode));
                Ok(finite_period(length, node.speed))
            }
            Node::Blend1D { time_sync, .. } | Node::Blend2D { time_sync, .. } => {
                let weights = self.blend_weights(slot);
                if *time_sync == BlendTimeSync::Phase || self.slot_sync_group(slot).is_some() {
                    return self.weighted_period(&weights);
                }
                let mut duration = Duration::ZERO;
                for (child, weight) in weights {
                    if weight > 0.0 {
                        let Some(period) = self.cycle_duration(self.clock_node(child))? else {
                            return Ok(None);
                        };
                        duration = duration.max(period);
                    }
                }
                Ok(Some(duration))
            }
            Node::Layer { .. } | Node::Machine(_) => unreachable!("clock node is a clip or blend"),
        }
    }

    pub(super) fn weighted_period(
        &mut self,
        weights: &[(usize, f64); 3],
    ) -> Result<Option<Duration>, EvalError> {
        let mut time = 0.0;
        let mut total = 0.0;
        for &(child, weight) in weights {
            if weight > 0.0
                && let Some(duration) = self.cycle_duration(self.clock_node(child))?
                && !duration.is_zero()
            {
                time += duration.as_secs_f64() * weight;
                total += weight;
            }
        }
        if total == 0.0 {
            return Ok(None);
        }
        Ok(Duration::try_from_secs_f64(time / total)
            .ok()
            .filter(|duration| !duration.is_zero()))
    }
}

pub(super) fn duration_cycle_length(duration: Duration, mode: PropertyPlaybackMode) -> f64 {
    let duration = duration.as_secs_f64();
    if mode == PropertyPlaybackMode::PingPong {
        2.0 * duration
    } else {
        duration
    }
}

pub(super) fn finite_period(length: f64, speed: f32) -> Option<Duration> {
    if speed <= 0.0 || !speed.is_finite() {
        return None;
    }
    Duration::try_from_secs_f64(length / f64::from(speed)).ok()
}
