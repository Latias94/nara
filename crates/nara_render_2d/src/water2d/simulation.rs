use super::{WaterSurface2d, finite_range};
use nara_ecs::Component;
use std::time::Duration;

const HZ: u32 = 120;
pub(super) const MAX_STEPS: u32 = 12;
const NANOS: u128 = 1_000_000_000;

/// Displacements and speeds in local units. Each end has a free boundary.
#[derive(Debug, Clone, Component)]
pub struct WaterSurface2dState {
    heights: Vec<f32>,
    velocities: Vec<f32>,
    width: f32,
    ticks: u64,
    remainder: u128,
    // Modified upper diagonal and RHS of the tridiagonal velocity solve.
    work: Vec<[f64; 2]>,
    pub(super) dirty: bool,
    pub(super) frame: Option<(u64, nara_app::SimClock, u32)>,
}

impl Default for WaterSurface2dState {
    fn default() -> Self {
        Self::new(&WaterSurface2d::default())
    }
}

impl WaterSurface2dState {
    pub fn new(surface: &WaterSurface2d) -> Self {
        let n = surface.columns.clamp(2, 512) as usize;
        Self {
            heights: vec![0.; n],
            velocities: vec![0.; n],
            work: vec![[0.; 2]; n],
            width: surface.width(),
            ticks: 0,
            remainder: 0,
            dirty: true,
            frame: None,
        }
    }

    pub fn heights(&self) -> &[f32] {
        &self.heights
    }
    pub fn velocities(&self) -> &[f32] {
        &self.velocities
    }
    pub fn time(&self) -> f32 {
        self.elapsed_seconds() as f32
    }

    fn elapsed_seconds(&self) -> f64 {
        self.ticks as f64 / f64::from(HZ)
    }

    // The shader's two waves advance at 2 and 3 radians per second.
    pub(super) fn phase(&self) -> f32 {
        self.elapsed_seconds().rem_euclid(std::f64::consts::TAU) as f32
    }

    pub fn reset(&mut self) {
        self.heights.fill(0.);
        self.velocities.fill(0.);
        self.ticks = 0;
        self.remainder = 0;
        self.dirty = true;
    }

    pub(super) fn configure(&mut self, surface: &WaterSurface2d) {
        let n = surface.columns.clamp(2, 512) as usize;
        if self.heights.len() != n {
            self.heights.resize(n, 0.);
            self.velocities.resize(n, 0.);
            self.work.resize(n, [0.; 2]);
            self.reset();
        }
        self.width = surface.width();
        let limit = surface.limit();
        for (h, v) in self.heights.iter_mut().zip(&mut self.velocities) {
            if h.abs() > limit {
                *h = h.clamp(-limit, limit);
                *v = 0.;
                self.dirty = true;
            }
        }
    }

    pub(super) fn x(&self, i: usize) -> f32 {
        // Center the integer numerator first so mirrored columns have identical magnitudes.
        let last = (self.heights.len() - 1) as f32;
        (i as f32 - last * 0.5) * (self.width / last)
    }

    /// Apply a raised cosine impulse. Sub-column splashes still excite the closest sample.
    pub fn splash(&mut self, local_x: f32, velocity: f32, radius: f32) {
        if !local_x.is_finite() || !velocity.is_finite() || !radius.is_finite() {
            return;
        }
        let radius = radius.max(self.width / (self.heights.len() - 1) as f32);
        for i in 0..self.heights.len() {
            let d = (self.x(i) - local_x).abs() / radius;
            if d < 1.0 {
                let v = self.velocities[i] + velocity * cosine_weight(d);
                self.velocities[i] = v.clamp(-f32::MAX, f32::MAX);
            }
        }
    }

    /// Linearly interpolated displacement, clamped to the two end columns.
    pub fn height_at(&self, local_x: f32) -> f32 {
        if !local_x.is_finite() {
            return 0.;
        }
        let last = self.heights.len() - 1;
        let sample = (local_x / self.width + 0.5).clamp(0., 1.) * last as f32;
        let i = (sample as usize).min(last - 1);
        let t = sample - i as f32;
        self.heights[i] * (1. - t) + self.heights[i + 1] * t
    }

    /// Advance a standalone surface by one frame. Discard excess hitch debt.
    pub fn advance(&mut self, surface: &WaterSurface2d, delta: Duration) {
        self.configure(surface);
        self.integrate(surface, delta, MAX_STEPS);
    }

    pub(super) fn integrate(
        &mut self,
        surface: &WaterSurface2d,
        delta: Duration,
        budget: u32,
    ) -> u32 {
        if !surface.enabled || delta.is_zero() {
            return 0;
        }
        // Integer fractional ticks avoid frame-rate dependent floating point drift.
        // Snap deltas rounded to the nearest nanosecond (e.g. 1/120 s).
        let ticks = delta.as_nanos() * u128::from(HZ);
        let nearest = ((ticks + NANOS / 2) / NANOS) * NANOS;
        self.remainder += if ticks.abs_diff(nearest) <= u128::from(HZ / 2) {
            nearest
        } else {
            ticks
        };
        let steps = (self.remainder / NANOS).min(u128::from(budget)) as u32;
        self.remainder %= NANOS;
        for _ in 0..steps {
            self.ticks += 1;
            if self
                .heights
                .iter()
                .chain(&self.velocities)
                .all(|&v| v == 0.)
            {
                continue;
            }
            let passes = surface.wave_passes.clamp(1, 16);
            for _ in 0..passes {
                self.propagate(surface, passes);
            }
            self.dirty = true;
        }
        steps
    }

    // Implicit midpoint on the coupled spring system. With K the positive spring
    // matrix and h half a pass, solve (I + h D + h² K) v_mid = v - h K y.
    // The matrix is strictly diagonally dominant. Midpoint loses precisely the
    // damping work, so increasing stiffness or coupling cannot inject energy.
    fn propagate(&mut self, surface: &WaterSurface2d, passes: u8) {
        let h = 0.5 / (f64::from(HZ) * f64::from(passes));
        let tension = f64::from(finite_range(surface.tension, 0., 1e12));
        let damping = f64::from(finite_range(surface.damping, 0., 1e12));
        let coupling = f64::from(finite_range(surface.spread, 0., 1.)) * f64::from(HZ * HZ);
        let off = h * h * coupling;
        let base = 1. + h * damping + h * h * tension;
        let last = self.heights.len() - 1;
        let mut prev = [0., 0.];
        for i in 0..=last {
            let y = f64::from(self.heights[i]);
            let left = f64::from(self.heights[i.saturating_sub(1)]);
            let right = f64::from(self.heights[(i + 1).min(last)]);
            let force = coupling * ((left - y) + (right - y)) - tension * y;
            let rhs = f64::from(self.velocities[i]) + h * force;
            let degree = if i == 0 || i == last { 1. } else { 2. };
            let pivot = base + off * (degree - prev[0]);
            prev = [off / pivot, (rhs + off * prev[1]) / pivot];
            self.work[i] = prev;
        }
        let limit = f64::from(surface.limit());
        let mut mid = 0.;
        for i in (0..=last).rev() {
            let [upper, rhs] = self.work[i];
            mid = rhs + upper * mid;
            let y = f64::from(self.heights[i]) + 2. * h * mid;
            let v = 2. * mid - f64::from(self.velocities[i]);
            self.heights[i] = y.clamp(-limit, limit) as f32;
            self.velocities[i] = if y.abs() >= limit {
                0.
            } else {
                (v as f32).clamp(-f32::MAX, f32::MAX)
            };
        }
    }
}

// cos²(pi d/2), evaluated with the same arithmetic on native and Wasm.
// On [0, pi/2] the first omitted cosine term is below 7e-11.
fn cosine_weight(d: f32) -> f32 {
    let x = f64::from(d) * std::f64::consts::FRAC_PI_2;
    let mut cos = 1.;
    for k in (1..=7).rev() {
        cos = 1. - x * x * cos / f64::from(2 * k * (2 * k - 1));
    }
    (cos * cos) as f32
}

#[test]
fn wave_phase_advances_one_step_after_a_hundred_million_ticks() {
    let surface = WaterSurface2d::default();
    let mut state = WaterSurface2dState {
        ticks: 100_000_000,
        ..WaterSurface2dState::new(&surface)
    };
    let before = state.phase();
    state.advance(&surface, Duration::from_nanos(8_333_333));
    let after = state.phase();
    assert!((0.0..std::f32::consts::TAU).contains(&after));
    let delta = (after - before).rem_euclid(std::f32::consts::TAU);
    assert!((delta - 1. / HZ as f32).abs() < 1e-6);
    state.reset();
    assert_eq!(state.phase(), 0.);
}
