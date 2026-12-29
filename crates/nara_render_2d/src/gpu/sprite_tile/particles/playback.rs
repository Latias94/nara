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
    deferred_burst: u32,
    shifts: VecDeque<OriginShift>,
    applied_origin: u64,
}

#[derive(Clone, Copy)]
struct OriginShift {
    generation: u64,
    offset: [f64; 2],
}

#[derive(Clone)]
struct StepRun {
    first_frame: u64,
    steps: u64,
    params: SimulationParams,
    origin: u64,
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
    origin: u64,
}

impl Simulated {
    fn needs_dispatch(self, params: &SimulationParams) -> bool {
        (!self.started && params.allows_births())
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
        self.started |= params.allows_births();
    }
}

impl Playback {
    pub(super) fn rebase(&mut self, generation: u64, offset: [f64; 2]) {
        if offset != [0.0; 2] && (self.simulated.started || !self.pending.is_empty()) {
            self.shifts.push_back(OriginShift { generation, offset });
            self.compact_shifts();
        }
    }

    // Only pending steps can distinguish two shifts since the last commit.
    // Fold each interval into its final generation, preserving every referenced boundary.
    fn compact_shifts(&mut self) {
        let mut next = self.pending.iter().peekable();
        let mut kept = 0;
        for index in 0..self.shifts.len() {
            let mut shift = self.shifts[index];
            if kept > 0 {
                let previous = self.shifts[kept - 1];
                while next
                    .next_if(|run| run.origin < previous.generation)
                    .is_some()
                {}
                if next.peek().is_none_or(|run| run.origin >= shift.generation) {
                    kept -= 1;
                    for (value, delta) in shift.offset.iter_mut().zip(previous.offset) {
                        *value += delta;
                    }
                }
            }
            self.shifts[kept] = shift;
            kept += 1;
        }
        self.shifts.truncate(kept);
    }

    pub(super) fn restart(&mut self) {
        self.pending.clear();
        self.simulated = Simulated::default();
        self.pending_reset = true;
        self.deferred_burst = 0;
        self.shifts.clear();
    }

    pub(super) fn enqueue(
        &mut self,
        (time, origin): (VirtualTime, u64),
        settings: &GpuParticleEmitter2d,
        affine: Option<Affine2>,
        burst: u32,
    ) {
        let burst = if affine.is_some() {
            std::mem::take(&mut self.deferred_burst).saturating_add(burst)
        } else {
            self.deferred_burst = self.deferred_burst.saturating_add(burst);
            0
        };
        let mut params = SimulationParams::new(
            settings,
            affine.unwrap_or(Affine2::IDENTITY),
            time.delta_seconds(),
            burst,
        );
        if affine.is_none() {
            params.suspend_births();
        }
        if self.pending.is_empty() && !self.simulated.needs_dispatch(&params) {
            return;
        }
        if let Some(run) = self.pending.back_mut()
            && burst == 0
            && run.origin == origin
            && run.first_frame.checked_add(run.steps) == Some(time.frame)
            && bytemuck::bytes_of(&run.params) == bytemuck::bytes_of(&params)
        {
            run.steps += 1;
        } else {
            self.pending.push_back(StepRun {
                first_frame: time.frame,
                steps: 1,
                params,
                origin,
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
                ..first.clone()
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
        self.compact_shifts();
        if bursts != 0 {
            let Some((index, run)) = self
                .pending
                .iter_mut()
                .enumerate()
                .skip(usize::from(preserve_burst))
                .find(|(_, run)| run.params.allows_births())
            else {
                self.deferred_burst = self.deferred_burst.saturating_add(bursts);
                return;
            };
            let mut first = run.clone();
            first.steps = 1;
            first.params.add_burst(bursts);
            if run.steps == 1 {
                *run = first;
            } else {
                run.first_frame += 1;
                run.steps -= 1;
                self.pending.insert(index, first);
            }
        }
    }

    /// Paused emitters can submit a pending reset or origin shift without advancing time.
    pub(super) fn plan(
        &self,
        through_frame: Option<u64>,
        origin: u64,
        uniforms: &mut Vec<SimulationParams>,
    ) -> Option<RecordedSteps> {
        if origin < self.applied_origin {
            return None;
        }
        let shift = shift_between(&self.shifts, self.applied_origin, origin);
        if self.simulated.started && shift != [0.0; 2] {
            uniforms.push(SimulationParams::origin_shift(shift));
        }
        let mut simulated = self.simulated;
        let mut steps = 0;
        'runs: for run in &self.pending {
            if run.origin > origin {
                break;
            }
            let Some(frame_distance) =
                through_frame.and_then(|frame| frame.checked_sub(run.first_frame))
            else {
                break;
            };
            let mut remaining = run.steps.min(frame_distance.saturating_add(1));
            let mut params = run.params;
            if run.origin < origin {
                params.rebase_origin(shift_between(&self.shifts, run.origin, origin));
            }
            while remaining != 0 && simulated.needs_dispatch(&params) {
                if uniforms.len() == MAX_STEPS_PER_SUBMISSION {
                    break 'runs;
                }
                uniforms.push(params);
                simulated.dispatch(&params);
                remaining -= 1;
                steps += 1;
            }
            steps += remaining;
        }
        (steps != 0
            || self.pending_reset
            || self.shifts.front().is_some_and(|s| s.generation <= origin))
        .then_some(RecordedSteps {
            steps,
            simulated,
            reset: self.pending_reset,
            origin,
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
        for run in &mut self.pending {
            if run.origin < recorded.origin {
                run.params
                    .rebase_origin(shift_between(&self.shifts, run.origin, recorded.origin));
                run.origin = recorded.origin;
            }
        }
        while self
            .shifts
            .front()
            .is_some_and(|s| s.generation <= recorded.origin)
        {
            self.shifts.pop_front();
        }
        self.applied_origin = recorded.origin;
    }
}

fn shift_between(shifts: &VecDeque<OriginShift>, after: u64, through: u64) -> [f64; 2] {
    shifts
        .iter()
        .take_while(|shift| shift.generation <= through)
        .filter(|shift| shift.generation > after)
        .fold([0.0; 2], |sum, shift| {
            [sum[0] + shift.offset[0], sum[1] + shift.offset[1]]
        })
}

#[cfg(test)]
#[path = "../../../../tests/unit/gpu/sprite_tile/particle_playback.rs"]
mod tests;
