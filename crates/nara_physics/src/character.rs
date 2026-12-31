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

/// The last word preserves the exact half-height residual.
pub type PostureSnapshot = (f32, f32, Option<f32>, bool, bool, u64);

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

    pub fn snapshot(self) -> Option<PostureSnapshot> {
        let state = (
            self.standing_height,
            self.crouched_height,
            self.speed,
            self.crouching,
            self.stand_blocked,
            self.half_remainder.to_bits(),
        );
        Self::from_snapshot(state).map(|_| state)
    }

    pub fn from_snapshot(state: PostureSnapshot) -> Option<Self> {
        let (standing_height, crouched_height, speed, crouching, stand_blocked, bits) = state;
        let half_remainder = f64::from_bits(bits);
        // Only speed-limited steps accumulate rounding error. Their starting collider
        // can exceed the standing pose. The snapshot omits its dimensions, so use
        // the largest finite height here and check the actual half in adjustment.
        let max_height = if speed.is_some() {
            f32::MAX
        } else {
            standing_height
        };
        (standing_height.is_finite()
            && standing_height > crouched_height
            && crouched_height > 0.
            && speed.is_none_or(|s| s.is_finite() && s > 0.)
            && half_remainder.abs() <= f64::from(max_height) * 0.5 * f64::from(f32::EPSILON)
            && (!stand_blocked || half_remainder == 0.))
            .then_some(Self {
                standing_height,
                crouched_height,
                speed,
                crouching,
                stand_blocked,
                half_remainder,
            })
    }

    /// Check the requested pose in full before committing any part of a rise.
    pub fn adjustment(self, half: f32, radius: f32, seconds: f32) -> Option<PostureAdjustment> {
        let minimum = 2.0 * radius;
        let current = 2.0 * (half + radius);
        if !(half > 0.
            && radius >= 0.
            && self.half_remainder.abs() <= f64::from(half) * f64::from(f32::EPSILON)
            && self.standing_height.is_finite()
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
        if goal <= 0. {
            return None;
        }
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
        // A completed descent can span more than 53 bits of dynamic range.
        // Adding the rounded delta back to the half-height could erase the goal.
        let next_half = if change == delta {
            goal
        } else {
            (f64::from(half) + change) as f32
        };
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
        let mass = f64::from(mass);
        let reduced = mass / (1.0 + mass / f64::from(self.character_mass));
        let impulse = (reduced
            * f64::from(closing_speed)
            * f64::from(self.push_impulse_scale.clamp(0.0, 1.0))) as f32;
        if impulse.is_finite() { impulse } else { 0.0 }
    }
}

impl FixedCheckpoint for CharacterPosture {
    const KEY: &'static str = "nara.character-posture.v2";
    fn same_fixed_state(&self, saved: &Self) -> bool {
        self == saved && self.half_remainder.to_bits() == saved.half_remainder.to_bits()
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

/// Deferred dynamic-body push recorded during a character sweep and applied on the next step.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PendingCharacterPush<V> {
    pub target_entity: Entity,
    pub local_point: V,
    pub direction: V,
    pub velocity: V,
    pub push: CharacterPush,
}

impl<V: Copy> PendingCharacterPush<V> {
    /// Execution and checkpoints must agree on the order of noncommuting impulses.
    pub fn sort_key<K: Ord, const N: usize>(
        self,
        order: K,
        to_array: impl Fn(V) -> [f32; N],
    ) -> impl Ord {
        let bits = |v| to_array(v).map(crate::canon_f32_bits);
        (
            order,
            bits(self.local_point),
            bits(self.direction),
            bits(self.velocity),
            self.push.push_dynamic_bodies,
            crate::canon_f32_bits(self.push.character_mass),
            self.push.max_push_mass.map(crate::canon_f32_bits),
            crate::canon_f32_bits(self.push.push_impulse_scale),
        )
    }
}

/// Encodes deferred character pushes (filtered to tracked targets and canonically sorted).
pub fn encode_pending_pushes<V: Copy, const N: usize>(
    pushes: &[PendingCharacterPush<V>],
    out: &mut FixedBytes<'_>,
    to_array: impl Fn(V) -> [f32; N],
) {
    let mut tracked: Vec<_> = pushes
        .iter()
        .filter_map(|p| {
            let ord = out.order(p.target_entity);
            (ord != u64::MAX).then_some((ord, p))
        })
        .collect();
    tracked.sort_unstable_by_key(|&(ord, p)| p.sort_key(ord, &to_array));
    out.len_prefix(tracked.len());
    for (ord, pending) in tracked {
        out.u64(ord);
        out.floats(to_array(pending.local_point));
        out.floats(to_array(pending.direction));
        out.floats(to_array(pending.velocity));
        pending.push.encode_settings(out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn posture_snapshot_is_bit_exact_and_rejects_invalid_settings() {
        let mut state = CharacterPosture::new(2., 1.).snapshot().unwrap();
        for bits in [(-0.0_f64).to_bits(), 1, (-1e-9_f64).to_bits()] {
            state.5 = bits;
            assert_eq!(
                CharacterPosture::from_snapshot(state).unwrap().snapshot(),
                Some(state)
            );
        }
        for bits in [
            f64::NAN.to_bits(),
            f64::INFINITY.to_bits(),
            f64::MAX.to_bits(),
        ] {
            state.5 = bits;
            assert!(CharacterPosture::from_snapshot(state).is_none());
        }
        state.5 = 0;
        state.2 = Some(-1.);
        assert!(CharacterPosture::from_snapshot(state).is_none());
    }
    #[test]
    fn slow_posture_round_trips_each_step_above_standing_height() {
        for (initial, speed) in [
            (16., 5e-7),
            (2., 1e-8),
            (1e10, 100.),
            (1e30, 1e22),
            (f32::MAX * 0.5, 1e30),
        ] {
            for radius in [0., 0.25] {
                let mut posture = CharacterPosture::new(2., 1.);
                posture.speed = Some(speed);
                let mut half = initial;
                for frame in 0..64 {
                    let step = posture.adjustment(half, radius, 1.).unwrap();
                    half = step.next_half;
                    posture.commit_adjustment(step, false);
                    if frame == 0 {
                        assert_eq!(half, initial);
                        assert_eq!(posture.half_remainder, -f64::from(speed) * 0.5);
                    }
                    let state = posture.snapshot().unwrap();
                    let restored = CharacterPosture::from_snapshot(state).unwrap();
                    assert!(posture.same_fixed_state(&restored));
                    assert_eq!(restored.snapshot(), Some(state));
                    posture = restored;
                }
                assert!(half < initial);
            }
        }
    }

    #[test]
    fn residual_bits_and_collider_scale_gate_restore() {
        let original = CharacterPosture::new(2., 1.);
        assert_eq!(original.adjustment(1e30, 0., 1.).unwrap().next_half, 1.);
        let mut state = original.snapshot().unwrap();
        state.5 = (-0.0_f64).to_bits();
        let other = CharacterPosture::from_snapshot(state).unwrap();
        assert!(!original.same_fixed_state(&other));
        let mut world = World::new();
        let id = world.spawn_empty().id();
        let encode = |p: CharacterPosture| {
            let mut bytes = FixedBytes::new(&|_| None);
            p.encode(&world, id, &mut bytes);
            bytes.try_finish().unwrap()
        };
        assert_ne!(encode(original), encode(other));
        state.5 = 1.0_f64.to_bits();
        assert!(CharacterPosture::from_snapshot(state).is_none());
        state.2 = Some(2.);
        let large = CharacterPosture::from_snapshot(state).unwrap();
        assert!(large.adjustment(1., 0., 1.).is_none());
        assert!(large.adjustment(1e8, 0., 1.).is_some());
        state.4 = true;
        assert!(CharacterPosture::from_snapshot(state).is_none());
        state.4 = false;
        state.2 = None;
        state.5 = 1e-7_f64.to_bits();
        let posture = CharacterPosture::from_snapshot(state).unwrap();
        assert!(posture.adjustment(0.1, 0.4, 0.1).is_none());
        for (half, radius) in [(0., 0.1), (-0.1, 0.2), (1., -0.1), (f32::NAN, 0.)] {
            assert!(original.adjustment(half, radius, 0.1).is_none());
        }
    }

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
        assert_eq!(
            CharacterPush {
                character_mass: 0.5,
                ..push
            }
            .impulse(f32::MAX, 2.),
            1.
        );
        for invalid in [0.0, -1.0, f32::INFINITY, f32::NAN] {
            assert_eq!(push.impulse(invalid, 1.0), 0.0);
            assert_eq!(push.impulse(1.0, invalid), 0.0);
        }
    }

    #[test]
    fn pending_push_encoder_filters_untracked_and_is_order_invariant() {
        let mut world = nara_ecs::World::new();
        let a = world.spawn_empty().id();
        let untracked = world.spawn_empty().id();
        let ordinal = |e: Entity| (e == a).then_some(0);
        let p1 = PendingCharacterPush {
            target_entity: a,
            local_point: [-0.0_f32, 1.0],
            direction: [1.0, 0.0],
            velocity: [2.0, 0.0],
            push: CharacterPush::default(),
        };
        let p2 = PendingCharacterPush {
            target_entity: a,
            local_point: [0.0_f32, 2.0],
            direction: [0.0, 1.0],
            velocity: [0.0, 3.0],
            push: CharacterPush::default(),
        };
        let p_ignored = PendingCharacterPush {
            target_entity: untracked,
            ..p1
        };
        let mut out_a = FixedBytes::new(&ordinal);
        encode_pending_pushes(&[p2, p_ignored, p1], &mut out_a, |v| v);
        let mut out_b = FixedBytes::new(&ordinal);
        encode_pending_pushes(&[p1, p2], &mut out_b, |v| v);
        assert_eq!(out_a.finish(), out_b.finish());
        let (hz, zeta) = crate::spring_softness(0.5, 0.5, 100.0, 2.0, 1.0e-3);
        assert!(hz > 0.01 && hz < 120.0);
        assert!(zeta > 0.0 && zeta < 10.0);
        let (tiny_hz, tiny_zeta) = crate::spring_softness(1000.0, 0.0, 1.0e-44, 0.0, 1.0e-3);
        assert!(tiny_hz.is_finite() && tiny_zeta.is_finite() && tiny_zeta == 0.0);
        assert_eq!(
            crate::spring_softness(0.5, 0.5, 0.0, 0.0, 1.0e-3),
            (0.01, 0.0)
        );
        assert_eq!(crate::canon_f32_bits(-0.0), crate::canon_f32_bits(0.0));
    }
}
