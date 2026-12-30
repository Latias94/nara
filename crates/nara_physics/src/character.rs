use nara_app::{FixedBytes, FixedCheckpoint};
use nara_ecs::{Component, Entity, World};

/// Select the writer before restoring interpolation or applying an authored edit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PoseSource {
    Teleport,
    Motor,
    ExternalEdit,
    Simulation,
}

impl PoseSource {
    pub const fn resolve(teleport: bool, motor: bool, edited: bool) -> Self {
        if teleport {
            Self::Teleport
        } else if motor {
            Self::Motor
        } else if edited {
            Self::ExternalEdit
        } else {
            Self::Simulation
        }
    }
}

/// Shape-space decision. The residual tracks rounding of the adjustable half-height,
/// independently of the world-space position error accumulated by each motor.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PostureAdjustment {
    pub target_height: f32,
    pub next_half: f32,
    pub clearance: f32,
    remainder: f64,
}

/// Optional fixed-step motor posture for upright boxes and Y capsules. Heights include
/// both caps. The collider stores the current height. Restore this component, the
/// collider, controller and transform alongside a physics checkpoint.
#[derive(Component, Clone, Copy, Debug, PartialEq)]
pub struct CharacterPosture {
    pub standing_height: f32,
    pub crouched_height: f32,
    /// Maximum height change per second. None switches in one fixed tick.
    pub speed: Option<f32>,
    /// Set false to request standing. The motor retries until the full height fits.
    pub crouching: bool,
    /// Updated by the motor independently of movement ceiling hits.
    pub stand_blocked: bool,
    half_remainder: f64,
}

impl CharacterPosture {
    #[must_use]
    pub const fn new(standing_height: f32, crouched_height: f32) -> Self {
        Self {
            standing_height,
            crouched_height,
            speed: None,
            crouching: false,
            stand_blocked: false,
            half_remainder: 0.0,
        }
    }

    /// Returns the next full height, or None for an invalid configuration.
    pub fn next_height(self, current: f32, minimum: f32, seconds: f32) -> Option<f32> {
        self.adjustment((current - minimum) * 0.5, minimum * 0.5, seconds)
            .map(|step| step.next_half * 2.0 + minimum)
    }

    /// Check the requested pose in full before committing any part of a rise.
    pub fn adjustment(self, half: f32, radius: f32, seconds: f32) -> Option<PostureAdjustment> {
        let minimum = 2.0 * radius;
        let current = 2.0 * (half + radius);
        if !(self.standing_height.is_finite()
            && self.standing_height > self.crouched_height
            && self.crouched_height > 0.0
            && self.crouched_height > minimum
            && seconds.is_finite()
            && seconds >= 0.0
            && current.is_finite()
            && current > 0.0)
        {
            return None;
        }
        let target = if self.crouching {
            self.crouched_height
        } else {
            self.standing_height
        };
        let goal = target * 0.5 - radius;
        let delta = f64::from(goal) - f64::from(half);
        let pending = match self.speed {
            None => delta,
            Some(speed) if speed.is_finite() && speed > 0.0 => {
                let step = f64::from(speed) * f64::from(seconds) * 0.5;
                self.half_remainder + step.copysign(delta)
            }
            _ => return None,
        };
        // Keep the residual separate from the absolute height until rounding. Even
        // increments below the precision of an f64 sum at this height accumulate.
        let change = pending.clamp(delta.min(0.), delta.max(0.));
        let next_half = (f64::from(half) + change) as f32;
        Some(PostureAdjustment {
            target_height: target,
            next_half,
            clearance: 2.0 * (goal - half).max(0.0),
            remainder: if next_half == goal {
                0.
            } else {
                pending - (f64::from(next_half) - f64::from(half))
            },
        })
    }

    pub fn commit_adjustment(&mut self, step: PostureAdjustment, blocked: bool) {
        self.stand_blocked = blocked;
        self.half_remainder = if blocked { 0.0 } else { step.remainder };
    }
}

/// Optional motor override for dynamic-body impulses. Applies one central impulse per
/// contacted body, bounded by the closing speed and reduced mass. The default enables
/// pushing when attached. Set push_dynamic_bodies to false to override a 3D controller.
#[derive(Component, Clone, Copy, Debug, PartialEq)]
pub struct CharacterPush {
    pub push_dynamic_bodies: bool,
    pub character_mass: f32,
    /// Inclusive body mass limit. None admits any finite positive mass.
    pub max_push_mass: Option<f32>,
    /// Fraction of the inelastic normal impulse, clamped to [0, 1].
    pub push_impulse_scale: f32,
}

impl Default for CharacterPush {
    fn default() -> Self {
        Self {
            push_dynamic_bodies: true,
            character_mass: 1.0,
            max_push_mass: None,
            push_impulse_scale: 1.0,
        }
    }
}

impl CharacterPush {
    /// Invalid masses, non-finite input and separating contacts produce no impulse.
    #[must_use]
    pub fn impulse(self, mass: f32, closing_speed: f32) -> f32 {
        if !self.push_dynamic_bodies
            || !mass.is_finite()
            || mass <= 0.0
            || !self.character_mass.is_finite()
            || self.character_mass <= 0.0
            || self
                .max_push_mass
                .is_some_and(|cap| !cap.is_finite() || mass > cap)
            || !closing_speed.is_finite()
            || closing_speed <= 0.0
            || !self.push_impulse_scale.is_finite()
        {
            return 0.0;
        }
        let reduced = mass / (1.0 + mass / self.character_mass);
        let impulse = reduced * closing_speed * self.push_impulse_scale.clamp(0.0, 1.0);
        if impulse.is_finite() { impulse } else { 0.0 }
    }
}

impl FixedCheckpoint for CharacterPosture {
    const KEY: &'static str = "nara.character-posture.v2";
    fn same_fixed_state(&self, saved: &Self) -> bool {
        self == saved
    }
    fn encode(&self, _: &World, _: Entity, out: &mut FixedBytes<'_>) {
        out.floats([self.standing_height, self.crouched_height]);
        out.option(self.speed, |out, speed| out.f32(speed));
        out.flag(self.crouching);
        out.flag(self.stand_blocked);
        out.u64(self.half_remainder.to_bits());
    }
}

impl FixedCheckpoint for CharacterPush {
    const KEY: &'static str = "nara.character-push.v1";
    fn same_fixed_state(&self, saved: &Self) -> bool {
        self == saved
    }
    fn encode(&self, _: &World, _: Entity, out: &mut FixedBytes<'_>) {
        self.encode_settings(out);
    }
}

impl CharacterPush {
    /// Canonical input for checkpointing queued sweeps in either dimension.
    pub fn encode_settings(&self, out: &mut FixedBytes<'_>) {
        out.flag(self.push_dynamic_bodies);
        out.f32(self.character_mass);
        out.option(self.max_push_mass, |out, mass| out.f32(mass));
        out.f32(self.push_impulse_scale);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pending_writers_preempt_lower_priority_sources() {
        use PoseSource::*;
        for (inputs, source) in [
            ((true, true, true), Teleport),
            ((false, true, true), Motor),
            ((false, false, true), ExternalEdit),
            ((false, false, false), Simulation),
        ] {
            let (teleport, motor, edited) = inputs;
            assert_eq!(PoseSource::resolve(teleport, motor, edited), source);
        }
    }

    #[test]
    fn slow_posture_accounts_for_rounding_in_both_directions() {
        let mut posture = CharacterPosture::new(3., 1.);
        posture.speed = Some(1e-7);
        let mut half = 1.;
        for crouching in [false, true] {
            posture.crouching = crouching;
            for _ in 0..1000 {
                let step = posture.adjustment(half, 0., 0.1).unwrap();
                posture.commit_adjustment(step, false);
                half = step.next_half;
            }
            assert_eq!(half, if crouching { 1. } else { 1.000005 });
        }
    }

    #[test]
    fn push_is_bounded_and_rejects_invalid_inputs() {
        let push = CharacterPush {
            push_impulse_scale: 50.0,
            ..Default::default()
        };
        assert_eq!(push.impulse(1.0, 4.0), 2.0);
        for invalid in [0.0, -1.0, f32::INFINITY, f32::NAN] {
            assert_eq!(push.impulse(invalid, 1.0), 0.0);
            assert_eq!(push.impulse(1.0, invalid), 0.0);
        }
    }
}
