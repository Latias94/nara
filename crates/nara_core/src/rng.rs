//! Cross-platform bit-exact deterministic PRNG with named substreams.
//!
//! Uses `SplitMix64` for seed expansion and `Xoshiro256++` for state transitions.
//! Every operation uses fixed-width integer arithmetic so outputs match identically across
//! `x86_64`, `aarch64`, and `wasm32-unknown-unknown`.

/// Cross-platform bit-exact deterministic PRNG (`Xoshiro256++` seeded via `SplitMix64`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct DeterministicRng {
    state: [u64; 4],
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for DeterministicRng {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(serde::Deserialize)]
        #[serde(rename = "DeterministicRng")]
        struct WireState {
            state: [u64; 4],
        }

        WireState::deserialize(deserializer).map(|wire| Self::from_state(wire.state))
    }
}

impl DeterministicRng {
    /// Expands a 64-bit seed into a full 256-bit state using `SplitMix64`.
    #[must_use]
    pub const fn from_seed(seed: u64) -> Self {
        let (s0, z0) = splitmix64_next(seed);
        let (s1, z1) = splitmix64_next(z0);
        let (s2, z2) = splitmix64_next(z1);
        let (s3, _) = splitmix64_next(z2);
        Self::from_state([s0, s1, s2, s3])
    }

    /// Restores an exact 256-bit state. All-zero states are deterministically remapped
    /// to [`Self::from_seed`]`(0)` because `Xoshiro256++` cannot escape the zero state.
    #[must_use]
    pub const fn from_state(state: [u64; 4]) -> Self {
        if state[0] == 0 && state[1] == 0 && state[2] == 0 && state[3] == 0 {
            let (s0, z0) = splitmix64_next(0);
            let (s1, z1) = splitmix64_next(z0);
            let (s2, z2) = splitmix64_next(z1);
            let (s3, _) = splitmix64_next(z2);
            Self {
                state: [s0, s1, s2, s3],
            }
        } else {
            Self { state }
        }
    }

    /// Returns the raw 256-bit state for replay digests or save snapshots.
    #[must_use]
    pub const fn state(&self) -> [u64; 4] {
        self.state
    }

    /// Derives an independent child stream from a numeric key without mutating `self`.
    #[must_use]
    pub const fn fork_u64(&self, key: u64) -> Self {
        let mut mixed = self.state[0]
            ^ self.state[1].rotate_left(17)
            ^ self.state[2].rotate_left(31)
            ^ self.state[3].rotate_left(47);
        mixed = mix64(mixed ^ key.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        Self::from_seed(mixed)
    }

    /// Derives an independent child stream from a stable ASCII/UTF-8 label without mutating `self`.
    #[must_use]
    pub fn fork_label(&self, label: &str) -> Self {
        self.fork_u64(fnv1a64(label.as_bytes()))
    }

    /// Generates the next deterministic `u64`.
    #[inline]
    pub fn next_u64(&mut self) -> u64 {
        let result = self.state[0]
            .wrapping_add(self.state[3])
            .rotate_left(23)
            .wrapping_add(self.state[0]);

        let t = self.state[1] << 17;

        self.state[2] ^= self.state[0];
        self.state[3] ^= self.state[1];
        self.state[1] ^= self.state[2];
        self.state[0] ^= self.state[3];

        self.state[2] ^= t;
        self.state[3] = self.state[3].rotate_left(45);

        result
    }

    /// Generates the next deterministic `u32` using the upper 32 bits.
    #[inline]
    pub fn next_u32(&mut self) -> u32 {
        (self.next_u64() >> 32) as u32
    }

    /// Generates a uniform `f32` in `[0.0, 1.0)` with 24 bits of mantissa precision.
    #[inline]
    pub fn next_f32_unit(&mut self) -> f32 {
        const SCALE: f32 = 1.0 / ((1u32 << 24) as f32);
        ((self.next_u64() >> 40) as u32) as f32 * SCALE
    }

    /// Generates a uniform `f64` in `[0.0, 1.0)` with 53 bits of mantissa precision.
    #[inline]
    pub fn next_f64_unit(&mut self) -> f64 {
        const SCALE: f64 = 1.0 / ((1u64 << 53) as f64);
        ((self.next_u64() >> 11) as f64) * SCALE
    }

    /// Generates an unbiased `u32` in `0..upper`. Returns `0` when `upper == 0`.
    pub fn next_u32_bounded(&mut self, upper: u32) -> u32 {
        if upper <= 1 {
            return 0;
        }
        let upper64 = u64::from(upper);
        let threshold = upper.wrapping_neg() % upper;
        loop {
            let x = u64::from(self.next_u32());
            let m = x * upper64;
            if (m as u32) >= threshold {
                return (m >> 32) as u32;
            }
        }
    }

    /// Generates an unbiased `u32` in `min..max`. Returns `min` when `max <= min`.
    pub fn range_u32(&mut self, min: u32, max: u32) -> u32 {
        if max <= min {
            return min;
        }
        min + self.next_u32_bounded(max - min)
    }

    /// Generates an unbiased `i32` in `min..max`. Returns `min` when `max <= min`.
    pub fn range_i32(&mut self, min: i32, max: i32) -> i32 {
        if max <= min {
            return min;
        }
        let span = max.wrapping_sub(min) as u32;
        min.wrapping_add(self.next_u32_bounded(span) as i32)
    }

    /// Generates a uniform `f32` in `[min, max)`. Returns `min` when `max <= min` or non-finite.
    pub fn range_f32(&mut self, min: f32, max: f32) -> f32 {
        if !min.is_finite() || !max.is_finite() || max <= min {
            return min;
        }
        let span = f64::from(max) - f64::from(min);
        let sample = f64::from(min) + span * f64::from(self.next_f32_unit());
        (sample as f32).min(max.next_down())
    }

    /// Returns `true` with probability `probability` clamped to `[0.0, 1.0]`.
    pub fn chance(&mut self, probability: f32) -> bool {
        if probability <= 0.0 || !probability.is_finite() {
            return false;
        }
        if probability >= 1.0 {
            return true;
        }
        self.next_f32_unit() < probability
    }

    /// Selects a uniform element from `slice`, or `None` when empty.
    /// Rejects slices longer than `u32::MAX` by clamping to `u32::MAX` to keep indexing
    /// bit-identical between 32-bit Wasm and 64-bit hosts.
    pub fn choose<'a, T>(&mut self, slice: &'a [T]) -> Option<&'a T> {
        if slice.is_empty() {
            return None;
        }
        let len = u32::try_from(slice.len()).unwrap_or(u32::MAX);
        let index = self.next_u32_bounded(len) as usize;
        slice.get(index)
    }

    /// Performs an unbiased Fisher-Yates shuffle in place using `u32` bounds for 32/64-bit parity.
    pub fn shuffle<T>(&mut self, slice: &mut [T]) {
        let len = u32::try_from(slice.len()).unwrap_or(u32::MAX);
        for i in (1..len).rev() {
            let j = self.next_u32_bounded(i + 1);
            slice.swap(i as usize, j as usize);
        }
    }
}

const fn splitmix64_next(state: u64) -> (u64, u64) {
    let next = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    (mix64(next), next)
}

const fn mix64(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash = 0xCBF2_9CE4_8422_2325_u64;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::DeterministicRng;

    #[test]
    fn golden_sequence_is_bit_exact_and_reproducible() {
        let mut a = DeterministicRng::from_seed(0x4E41_5241_0001_u64);
        let mut b = DeterministicRng::from_seed(0x4E41_5241_0001_u64);
        let seq_a: [u64; 4] = std::array::from_fn(|_| a.next_u64());
        let seq_b: [u64; 4] = std::array::from_fn(|_| b.next_u64());
        assert_eq!(seq_a, seq_b);
        assert_eq!(
            seq_a,
            [
                0x50D8_2A50_32A9_EA2C,
                0x3079_59AB_C1BC_EF97,
                0x3E76_D8BD_22D0_1378,
                0x530C_939E_39A5_9F6E,
            ]
        );
        assert_eq!(
            DeterministicRng::from_state(a.state()).next_u64(),
            a.next_u64()
        );
    }

    #[test]
    fn zero_state_remaps_and_substreams_diverge_cleanly() {
        let mut zero = DeterministicRng::from_state([0; 4]);
        assert_ne!(zero.next_u64(), 0);

        let root = DeterministicRng::from_seed(42);
        let mut loot = root.fork_label("loot");
        let mut ai = root.fork_label("ai");
        assert_ne!(loot.next_u64(), ai.next_u64());
        assert_eq!(
            root.fork_label("loot").next_u64(),
            DeterministicRng::from_seed(42)
                .fork_label("loot")
                .next_u64()
        );

        let mut items = [1, 2, 3, 4, 5, 6, 7, 8];
        loot.shuffle(&mut items);
        assert_ne!(items, [1, 2, 3, 4, 5, 6, 7, 8]);
        let mut sorted = items;
        sorted.sort_unstable();
        assert_eq!(sorted, [1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn unit_and_bounded_ranges_respect_bounds() {
        let mut rng = DeterministicRng::from_seed(999);
        for _ in 0..256 {
            let f = rng.next_f32_unit();
            assert!((0.0..1.0).contains(&f));
            let d = rng.next_f64_unit();
            assert!((0.0..1.0).contains(&d));
            let u = rng.range_u32(10, 20);
            assert!((10..20).contains(&u));
            let i = rng.range_i32(-5, 5);
            assert!((-5..5).contains(&i));
        }
        assert!(!rng.chance(0.0));
        assert!(!rng.chance(f32::NAN));
        assert!(rng.chance(1.0));
        assert_eq!(rng.choose::<u32>(&[]), None);
    }

    #[cfg(feature = "serde")]
    #[test]
    fn deserialization_preserves_wire_state_and_remaps_zero() {
        let mut restored: DeterministicRng =
            serde_json::from_str(r#"{"state":[0,0,0,0]}"#).unwrap();
        let mut seeded = DeterministicRng::from_seed(0);
        assert_eq!(restored, seeded);
        assert_eq!(restored.next_u32_bounded(3), seeded.next_u32_bounded(3));

        let wire = r#"{"state":[1,2,3,4]}"#;
        let restored: DeterministicRng = serde_json::from_str(wire).unwrap();
        assert_eq!(restored.state(), [1, 2, 3, 4]);
        assert_eq!(serde_json::to_string(&restored).unwrap(), wire);
    }

    #[test]
    fn float_ranges_preserve_finiteness_and_exclude_the_upper_bound() {
        let mut rng = DeterministicRng::from_seed(999);
        let next = 1.0_f32.next_up();
        for _ in 0..256 {
            assert!((-f32::MAX..f32::MAX).contains(&rng.range_f32(-f32::MAX, f32::MAX)));
            assert_eq!(rng.range_f32(1.0, next), 1.0);
        }
    }
}
