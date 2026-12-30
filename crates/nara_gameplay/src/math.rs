//! Checked fixed-point and spatial primitives. No floating point in simulation.
use crate::GameplayError::{self, InvalidGeometry, Overflow};
use std::cmp::Ordering;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct GameplayValue {
    raw: i64,
}

impl GameplayValue {
    pub const SCALE: i64 = 65_536;
    pub const ZERO: Self = Self::from_raw(0);
    pub const ONE: Self = Self::from_raw(Self::SCALE);
    pub const fn from_raw(raw: i64) -> Self {
        Self { raw }
    }

    pub const fn raw(self) -> i64 {
        self.raw
    }

    pub fn from_int_checked(value: i64) -> Result<Self, GameplayError> {
        value
            .checked_mul(Self::SCALE)
            .map(Self::from_raw)
            .ok_or(Overflow)
    }

    pub fn from_f32_checked(value: f32) -> Result<Self, GameplayError> {
        // The half-open upper bound avoids rounding i64::MAX to 2^63.
        let value = f64::from(value);
        if !value.is_finite() {
            return Err(GameplayError::NonFinite);
        }
        if !(-140_737_488_355_328.0..140_737_488_355_328.0).contains(&value) {
            return Err(Overflow);
        }
        Ok(Self::from_raw((value * Self::SCALE as f64) as i64))
    }

    pub fn checked_add(self, rhs: Self) -> Result<Self, GameplayError> {
        self.raw
            .checked_add(rhs.raw)
            .map(Self::from_raw)
            .ok_or(Overflow)
    }

    pub fn checked_sub(self, rhs: Self) -> Result<Self, GameplayError> {
        self.raw
            .checked_sub(rhs.raw)
            .map(Self::from_raw)
            .ok_or(Overflow)
    }

    pub fn checked_mul(self, rhs: Self) -> Result<Self, GameplayError> {
        let raw = i128::from(self.raw) * i128::from(rhs.raw) / i128::from(Self::SCALE);
        i64::try_from(raw).map(Self::from_raw).map_err(|_| Overflow)
    }
}

/// One unit is 1/1024 of a world unit. Bounds apply to decoded data too.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(try_from = "i32", into = "i32"))]
pub struct SpatialUnits(i32);

impl SpatialUnits {
    pub const LIMIT: i32 = 1 << 30;
    pub const ZERO: Self = Self(0);
    pub fn new(value: i32) -> Result<Self, GameplayError> {
        if value.unsigned_abs() > Self::LIMIT as u32 {
            return Err(InvalidGeometry);
        }
        Ok(Self(value))
    }

    pub const fn raw(self) -> i32 {
        self.0
    }

    pub fn checked_add(self, rhs: Self) -> Result<Self, GameplayError> {
        let sum = i128::from(self.0) + i128::from(rhs.0);
        Self::new(i32::try_from(sum).map_err(|_| InvalidGeometry)?)
    }

    fn midpoint(self, other: Self) -> Self {
        Self(((i64::from(self.0) + i64::from(other.0)) / 2) as i32)
    }
}

impl TryFrom<i32> for SpatialUnits {
    type Error = GameplayError;
    fn try_from(v: i32) -> Result<Self, Self::Error> {
        Self::new(v)
    }
}

impl From<SpatialUnits> for i32 {
    fn from(v: SpatialUnits) -> Self {
        v.raw()
    }
}

// Every difference is at most 2^31. Three squared differences fit in u64.
fn delta(a: SpatialUnits, b: SpatialUnits) -> i128 {
    i128::from(a.0) - i128::from(b.0)
}
fn squared(v: i128) -> u128 {
    (v * v) as u128
}

macro_rules! geometry {
    ($pos:ident, $shape:ident, $ball:ident, $($axis:ident),+) => {
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
        #[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
        pub struct $pos {
            $(pub $axis: SpatialUnits),+
        }

        impl $pos {
            pub fn new($($axis: i32),+) -> Result<Self, GameplayError> {
                Ok(Self { $($axis: SpatialUnits::new($axis)?),+ })
            }

            pub fn distance_squared(self, other: Self) -> u128 {
                0 $(+ squared(delta(self.$axis, other.$axis)))+
            }

            pub fn translated(self, offset: Self) -> Result<Self, GameplayError> {
                Ok(Self { $($axis: self.$axis.checked_add(offset.$axis)?),+ })
            }
        }

        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        #[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
        pub enum $shape {
            $ball { center: $pos, radius: SpatialUnits },
            Aabb { min: $pos, max: $pos },
        }

        impl $shape {
            pub(crate) fn x_interval(self) -> (i64, i64) {
                match self {
                    Self::$ball { center, radius } => {
                        let x = i64::from(center.x.raw());
                        let radius = i64::from(radius.raw());
                        (x - radius, x + radius)
                    }
                    Self::Aabb { min, max } => (min.x.raw().into(), max.x.raw().into()),
                }
            }

            pub fn validate(self) -> Result<(), GameplayError> {
                match self {
                    Self::$ball { radius, .. } if radius.raw() < 0 => Err(InvalidGeometry),
                    Self::Aabb { min, max } if $(min.$axis > max.$axis)||+ => Err(InvalidGeometry),
                    _ => Ok(()),
                }
            }

            /// Interaction reference point. AABB midpoints truncate toward zero.
            pub fn center(self) -> $pos {
                match self {
                    Self::$ball { center, .. } => center,
                    Self::Aabb { min, max } => $pos {
                        $($axis: min.$axis.midpoint(max.$axis)),+
                    },
                }
            }

            pub fn contains(self, point: $pos, policy: crate::BoundaryPolicy) -> Result<bool, GameplayError> {
                self.validate()?;
                let inclusive = policy == crate::BoundaryPolicy::Inclusive;
                Ok(match self {
                    Self::$ball { center, radius } => {
                        let d = center.distance_squared(point);
                        let r = squared(i128::from(radius.0));
                        d < r || (inclusive && d == r)
                    }
                    Self::Aabb { min, max } if inclusive => {
                        $((min.$axis <= point.$axis && point.$axis <= max.$axis))&&+
                    }
                    Self::Aabb { min, max } => {
                        $((min.$axis < point.$axis && point.$axis < max.$axis))&&+
                    }
                })
            }

            /// Touching counts as contact. The largest sum of radii is 2^31.
            pub fn intersects(self, other: Self) -> Result<bool, GameplayError> {
                use $shape::*;
                self.validate()?;
                other.validate()?;
                Ok(match (self, other) {
                    ($ball { center: a, radius: r }, $ball { center: b, radius: s }) => {
                        a.distance_squared(b) <= squared(i128::from(r.0) + i128::from(s.0))
                    }
                    (Aabb { min: a, max: b }, Aabb { min: c, max: d }) => {
                        $((a.$axis <= d.$axis && c.$axis <= b.$axis))&&+
                    }
                    ($ball { center, radius }, Aabb { min, max })
                    | (Aabb { min, max }, $ball { center, radius }) => {
                        let nearest = $pos { $($axis: center.$axis.clamp(min.$axis, max.$axis)),+ };
                        center.distance_squared(nearest) <= squared(i128::from(radius.0))
                    }
                })
            }
        }
    };
}
geometry!(Position2, HitShape2d, Circle, x, y);
geometry!(Position3, HitShape3d, Sphere, x, y, z);
impl From<Position2> for Position3 {
    fn from(v: Position2) -> Self {
        Self {
            x: v.x,
            y: v.y,
            z: SpatialUnits::ZERO,
        }
    }
}

/// Exact high and low halves of a product. The middle column sums three 64-bit limbs.
pub fn mul_u128_wide(a: u128, b: u128) -> (u128, u128) {
    const MASK: u128 = u64::MAX as u128;
    let (ah, al) = (a >> 64, a & MASK);
    let (bh, bl) = (b >> 64, b & MASK);
    let (ll, lh, hl, hh) = (al * bl, al * bh, ah * bl, ah * bh);
    let mid = (ll >> 64) + (lh & MASK) + (hl & MASK);
    (
        hh + (lh >> 64) + (hl >> 64) + (mid >> 64),
        (mid << 64) | (ll & MASK),
    )
}

pub const Q15_ONE: i16 = 32_767;

pub const OMNIDIRECTIONAL: i16 = i16::MIN;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(try_from = "[i16; 3]", into = "[i16; 3]"))]
pub struct FacingQ15([i16; 3]);

impl TryFrom<[i16; 3]> for FacingQ15 {
    type Error = GameplayError;
    fn try_from(v: [i16; 3]) -> Result<Self, Self::Error> {
        Self::new(v[0], v[1], v[2])
    }
}

impl From<FacingQ15> for [i16; 3] {
    fn from(v: FacingQ15) -> Self {
        v.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FacingRank {
    Aligned(FacingScore),
    Coincident,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FacingScore {
    dot: i128,
    distance_sq: u128,
}

impl FacingRank {
    /// Compare candidates sampled with the same facing. Greater is more aligned.
    pub fn compare(self, other: Self) -> Ordering {
        use FacingRank::*;
        match (self, other) {
            (Coincident, Coincident) => Ordering::Equal,
            (Coincident, _) => Ordering::Greater,
            (_, Coincident) => Ordering::Less,
            (Aligned(a), Aligned(b)) => a.dot.signum().cmp(&b.dot.signum()).then_with(|| {
                let order = mul_u128_wide(squared(a.dot), b.distance_sq)
                    .cmp(&mul_u128_wide(squared(b.dot), a.distance_sq));
                if a.dot < 0 { order.reverse() } else { order }
            }),
        }
    }
}

impl FacingQ15 {
    pub fn new(x: i16, y: i16, z: i16) -> Result<Self, GameplayError> {
        let v = [x, y, z];
        if v.contains(&i16::MIN) {
            return Err(InvalidGeometry);
        }
        Ok(Self(v))
    }

    /// Returns None outside the cone. Absolute dot is below 3 * 2^46, so
    /// both threshold products are bounded by 9 * 2^122 < 2^126.
    pub fn rank(
        self,
        origin: impl Into<Position3>,
        target: impl Into<Position3>,
        minimum_facing_q15: i16,
    ) -> Result<Option<FacingRank>, GameplayError> {
        let (o, t) = (origin.into(), target.into());
        let [x, y, z] = self.0.map(i128::from);
        let norm = squared(x) + squared(y) + squared(z);
        if norm == 0 && minimum_facing_q15 != OMNIDIRECTIONAL {
            return Err(InvalidGeometry);
        }
        let distance_sq = t.distance_squared(o);
        if distance_sq == 0 {
            return Ok(Some(FacingRank::Coincident));
        }
        let dot = x * delta(t.x, o.x) + y * delta(t.y, o.y) + z * delta(t.z, o.z);
        let min = i128::from(minimum_facing_q15);
        let passes = minimum_facing_q15 == OMNIDIRECTIONAL
            || match (dot < 0, min < 0) {
                (true, false) => false,
                (false, true) => true,
                _ => {
                    let a = squared(dot) * squared(i128::from(Q15_ONE));
                    let b = squared(min) * norm * distance_sq;
                    if dot < 0 { a <= b } else { a >= b }
                }
            };
        Ok(passes.then_some(FacingRank::Aligned(FacingScore { dot, distance_sq })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const L: i32 = SpatialUnits::LIMIT;
    fn p(x: i32, y: i32) -> Position2 {
        Position2::new(x, y).unwrap()
    }

    fn p3(v: i32) -> Position3 {
        Position3::new(v, v, v).unwrap()
    }

    fn units(n: i32) -> SpatialUnits {
        SpatialUnits::new(n).unwrap()
    }

    #[test]
    fn arithmetic_truncates_toward_zero_and_checks_narrowing() {
        let raw = GameplayValue::from_raw;
        assert_eq!(raw(-1).checked_mul(raw(32768)), Ok(raw(0)));
        assert_eq!(raw(-3).checked_mul(raw(32768)), Ok(raw(-1)));
        assert_eq!(
            raw(i64::MIN).checked_mul(GameplayValue::ONE),
            Ok(raw(i64::MIN))
        );
        assert_eq!(raw(i64::MIN).checked_mul(raw(i64::MIN)), Err(Overflow));
        assert_eq!(raw(i64::MAX).checked_add(raw(1)), Err(Overflow));
        assert_eq!(raw(i64::MIN).checked_sub(raw(1)), Err(Overflow));
        assert_eq!(GameplayValue::from_int_checked(1 << 47), Err(Overflow));
        assert_eq!(
            GameplayValue::from_int_checked(-(1 << 47)),
            Ok(raw(i64::MIN))
        );
    }

    #[test]
    fn float_input_uses_exact_half_open_bounds() {
        let from = GameplayValue::from_f32_checked;
        let upper = 2_f32.powi(47);
        assert_eq!(from(upper), Err(Overflow));
        assert_eq!(from(-upper), Ok(GameplayValue::from_raw(i64::MIN)));
        assert!(from(upper.next_down()).is_ok());
        assert_eq!(from((-upper).next_down()), Err(Overflow));
        assert_eq!(from(-0.0), Ok(GameplayValue::ZERO));
        assert_eq!(from(-0.5), Ok(GameplayValue::from_raw(-32768)));
        for f in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert_eq!(from(f), Err(GameplayError::NonFinite));
        }
    }

    #[test]
    fn extreme_coordinates_are_widened_before_subtraction() {
        assert_eq!(p3(-L).distance_squared(p3(L)), 3u128 << 62);
        assert_eq!(p(-L, -L).distance_squared(p(L, L)), 1u128 << 63);
        for bad in [-L - 1, L + 1, i32::MIN, i32::MAX] {
            assert_eq!(SpatialUnits::new(bad), Err(InvalidGeometry));
        }
        let ball = |center| HitShape3d::Sphere {
            center,
            radius: units(L),
        };
        assert_eq!(ball(p3(-L)).intersects(ball(p3(L))), Ok(false));
        assert_eq!(
            ball(p3(-L)).intersects(ball(Position3::new(L, -L, -L).unwrap())),
            Ok(true)
        );
        let bounds = HitShape3d::Aabb {
            min: p3(-L),
            max: p3(L),
        };
        assert_eq!(bounds.center(), p3(0));
        assert_eq!(bounds.intersects(ball(p3(L))), Ok(true));
        assert_eq!(
            HitShape3d::Aabb {
                min: p3(L),
                max: p3(-L)
            }
            .intersects(bounds),
            Err(InvalidGeometry)
        );
    }

    #[test]
    fn mixed_shapes_use_closest_point_and_closed_boundaries() {
        let rect = HitShape2d::Aabb {
            min: p(-3, 1),
            max: p(0, 4),
        };
        assert_eq!(rect.center(), p(-1, 2));
        let circle = |r| HitShape2d::Circle {
            center: p(3, 8),
            radius: units(r),
        };
        assert_eq!(rect.intersects(circle(5)), Ok(true));
        assert_eq!(circle(4).intersects(rect), Ok(false));
        assert_eq!(circle(-1).intersects(rect), Err(InvalidGeometry));
        assert_eq!(
            rect.intersects(HitShape2d::Aabb {
                min: p(0, 4),
                max: p(L, L)
            }),
            Ok(true)
        );
        assert_eq!(
            rect.intersects(HitShape2d::Aabb {
                min: p(1, 4),
                max: p(L, L)
            }),
            Ok(false)
        );
        let point = HitShape3d::Aabb {
            min: p3(L),
            max: p3(L),
        };
        assert_eq!(point.center(), p3(L));
        assert_eq!(point.intersects(point), Ok(true));
        assert_eq!(
            point.intersects(HitShape3d::Sphere {
                center: p3(-L),
                radius: units(L)
            }),
            Ok(false)
        );
    }

    #[test]
    fn volume_edges_and_translation_respect_domain_limits() {
        use crate::BoundaryPolicy::{Exclusive, Inclusive};
        let sphere = HitShape3d::Sphere {
            center: p3(0),
            radius: units(L),
        };
        let edge = Position3::new(0, L, 0).unwrap();
        assert_eq!(sphere.contains(edge, Inclusive), Ok(true));
        assert_eq!(sphere.contains(edge, Exclusive), Ok(false));
        let bounds = HitShape2d::Aabb {
            min: p(-L, -L),
            max: p(L, L),
        };
        assert_eq!(bounds.contains(p(L, 0), Exclusive), Ok(false));
        assert_eq!(bounds.contains(p(L, 0), Inclusive), Ok(true));
        assert_eq!(p3(L).translated(p3(-L)), Ok(p3(0)));
        assert_eq!(p3(L).translated(p3(L)), Err(InvalidGeometry));
        assert_eq!(p3(-L).translated(p3(-1)), Err(InvalidGeometry));
        let left = HitShape2d::Circle {
            center: p(-L, 0),
            radius: units(L),
        };
        let right = HitShape2d::Circle {
            center: p(L, 0),
            radius: units(L),
        };
        assert_eq!(left.intersects(right), Ok(true));
    }

    #[test]
    fn wide_product_carries_into_the_high_half() {
        assert_eq!(mul_u128_wide(u128::MAX, u128::MAX), (u128::MAX - 1, 1));
        assert_eq!(mul_u128_wide(1 << 127, 2), (1, 0));
        assert_eq!(mul_u128_wide(0, u128::MAX), (0, 0));
        for a in [1, 17, 1 << 64, (1 << 96) - 1, u128::MAX] {
            for b in [1, 2, 1 << 63, (1 << 64) - 1, 1 << 127] {
                let wide = mul_u128_wide(a, b);
                assert_eq!(wide, mul_u128_wide(b, a));
                assert_eq!(wide.1, a.wrapping_mul(b));
                if let Some(n) = a.checked_mul(b) {
                    assert_eq!(wide, (0, n));
                }
            }
        }
    }

    #[test]
    fn signed_cone_and_exact_ranking() {
        let f = FacingQ15::new(1, 0, 0).unwrap();
        let rank = |x, y| f.rank(p(0, 0), p(x, y), OMNIDIRECTIONAL).unwrap().unwrap();
        assert_eq!(rank(1, 0).compare(rank(1, 1)), Ordering::Greater);
        assert_eq!(rank(1, 1).compare(rank(9, 9)), Ordering::Equal);
        assert_eq!(rank(0, 0).compare(rank(1, 0)), Ordering::Greater);
        assert_eq!(rank(-1, 0).compare(rank(-1, 1)), Ordering::Less);
        assert_eq!(rank(-1, 1).compare(rank(0, 1)), Ordering::Less);
        for (x, y, threshold, passes) in [
            (1, 0, Q15_ONE, true),
            (-1, 0, -Q15_ONE, true),
            (-1, 0, -32766, false),
            (-1, 1, -23170, true),
            (-1, 1, -23169, false),
            (1, 1, 23170, false),
            (1, 1, 23169, true),
            (0, 1, 0, true),
            (-1, 0, 0, false),
            (1, 0, -1, true),
        ] {
            assert_eq!(
                f.rank(p(0, 0), p(x, y), threshold).unwrap().is_some(),
                passes
            );
        }
    }

    #[test]
    fn extreme_facing_uses_full_width_and_rejects_undefined_directions() {
        let q = Q15_ONE;
        let f = FacingQ15::new(q, q, q).unwrap();
        let o = p3(-L);
        let exact = f.rank(o, p3(L), q).unwrap().unwrap();
        let near = Position3::new(L, L, L - 1).unwrap();
        assert!(f.rank(o, near, q).unwrap().is_none());
        assert_eq!(
            exact.compare(f.rank(o, near, 0).unwrap().unwrap()),
            Ordering::Greater
        );
        let zero = FacingQ15::new(0, 0, 0).unwrap();
        assert_eq!(zero.rank(o, o, 0), Err(InvalidGeometry));
        assert!(zero.rank(o, near, OMNIDIRECTIONAL).unwrap().is_some());
        assert_eq!(FacingQ15::new(i16::MIN, 0, 0), Err(InvalidGeometry));
    }
}
