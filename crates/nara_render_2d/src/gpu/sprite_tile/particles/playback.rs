use std::collections::VecDeque;

use nara_app::VirtualTime;
use nara_core::Affine2;
use nara_render_data::GpuParticleEmitter2d;

use super::compute::SimulationParams;

const MAX_STEPS_PER_SUBMISSION: usize = 32;
const MAX_PENDING_STEPS: u64 = 64;

#[derive(Clone, Default)]
pub(super) struct Playback {
    pending: VecDeque<StepRun>,
    simulated: Simulated,
    pending_reset: bool,
}

#[derive(Clone)]
struct StepRun {
    first_frame: u64,
    steps: u64,
    params: SimulationParams,
}

#[derive(Clone, Copy, Default)]
struct Simulated {
    started: bool,
    youngest_age: f32,
    lifetime_bound: f32,
}

pub(super) struct RecordedSteps {
    steps: u64,
    simulated: Simulated,
    pub(super) reset: bool,
}

impl Simulated {
    fn needs_dispatch(self, params: &SimulationParams) -> bool {
        !self.started
            || self.youngest_age < self.lifetime_bound
            || params.emits_continuously()
            || params.immediate_burst() != 0
    }

    fn dispatch(&mut self, params: &SimulationParams) {
        self.youngest_age += params.dt();
        if params.emits_continuously()
            || params.immediate_burst() != 0
            || (!self.started && params.bursts())
        {
            let surviving_bound = if self.youngest_age < self.lifetime_bound {
                self.lifetime_bound
            } else {
                0.0
            };
            self.lifetime_bound = surviving_bound.max(params.maximum_lifetime());
            self.youngest_age = 0.0;
        }
        self.started = true;
    }
}

impl Playback {
    pub(super) fn restart(&mut self) {
        self.pending.clear();
        self.simulated = Simulated::default();
        self.pending_reset = true;
    }

    pub(super) fn enqueue(
        &mut self,
        time: VirtualTime,
        settings: &GpuParticleEmitter2d,
        affine: Affine2,
        burst: u32,
    ) {
        let params = SimulationParams::new(settings, affine, time.delta_seconds(), burst);
        if self.pending.is_empty() && !self.simulated.needs_dispatch(&params) {
            return;
        }
        if let Some(run) = self.pending.back_mut()
            && burst == 0
            && run.first_frame.checked_add(run.steps) == Some(time.frame)
            && bytemuck::bytes_of(&run.params) == bytemuck::bytes_of(&params)
        {
            run.steps += 1;
        } else {
            self.pending.push_back(StepRun {
                first_frame: time.frame,
                steps: 1,
                params,
            });
        }
        self.bound_pending_steps();
    }

    fn bound_pending_steps(&mut self) {
        let mut pending_steps = self.pending.iter().map(|run| run.steps).sum::<u64>();
        if pending_steps <= MAX_PENDING_STEPS {
            return;
        }

        let preserve_burst =
            !self.simulated.started && self.pending.front().is_some_and(|run| run.params.bursts());
        if preserve_burst
            && let Some(first) = self.pending.front_mut()
            && first.steps > 1
        {
            let remainder = StepRun {
                first_frame: first.first_frame + 1,
                steps: first.steps - 1,
                params: first.params,
            };
            first.steps = 1;
            self.pending.insert(1, remainder);
        }

        let mut bursts = 0_u32;
        while pending_steps > MAX_PENDING_STEPS {
            let index = usize::from(preserve_burst);
            let Some(run) = self.pending.get_mut(index) else {
                break;
            };
            let excess = pending_steps - MAX_PENDING_STEPS;
            let removed = excess.min(run.steps);
            bursts = bursts.saturating_add(run.params.immediate_burst());
            run.first_frame += removed;
            run.steps -= removed;
            pending_steps -= removed;
            if run.steps == 0 {
                self.pending.remove(index);
            }
        }
        if let Some(run) = self.pending.get_mut(usize::from(preserve_burst))
            && bursts != 0
        {
            let mut first = run.clone();
            first.steps = 1;
            first.params.add_burst(bursts);
            if run.steps == 1 {
                *run = first;
            } else {
                run.first_frame += 1;
                run.steps -= 1;
                self.pending.insert(usize::from(preserve_burst), first);
            }
        }
    }

    /// A paused emitter can still record its pending reset with no simulation steps.
    pub(super) fn plan(
        &self,
        through_frame: Option<u64>,
        uniforms: &mut Vec<SimulationParams>,
    ) -> Option<RecordedSteps> {
        let mut simulated = self.simulated;
        let mut steps = 0;
        'runs: for run in &self.pending {
            let Some(frame_distance) =
                through_frame.and_then(|frame| frame.checked_sub(run.first_frame))
            else {
                break;
            };
            let mut remaining = run.steps.min(frame_distance.saturating_add(1));
            while remaining != 0 && simulated.needs_dispatch(&run.params) {
                if uniforms.len() == MAX_STEPS_PER_SUBMISSION {
                    break 'runs;
                }
                uniforms.push(run.params);
                simulated.dispatch(&run.params);
                remaining -= 1;
                steps += 1;
            }
            steps += remaining;
        }
        (steps != 0 || self.pending_reset).then_some(RecordedSteps {
            steps,
            simulated,
            reset: self.pending_reset,
        })
    }

    pub(super) fn commit(&mut self, recorded: RecordedSteps) {
        self.simulated = recorded.simulated;
        self.pending_reset = false;
        let mut steps = recorded.steps;
        while steps != 0 {
            let Some(run) = self.pending.front_mut() else {
                break;
            };
            if steps < run.steps {
                run.first_frame += steps;
                run.steps -= steps;
                break;
            }
            steps -= run.steps;
            self.pending.pop_front();
        }
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/gpu/sprite_tile/particle_playback.rs"]
mod tests;
