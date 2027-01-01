//! Unit-tile noise. Periods count lattice cells per tile, with zero treated as one.
//! Pass f64 coordinates when shifting non-binary fractions by large tile counts:
//! wrapping cannot recover bits already rounded away by the caller's addition.
use std::f32::consts::FRAC_1_SQRT_2;

/// Stateless integer lattice hash, including for negative cells after wrapping.
pub fn hash(x: u32, y: u32, seed: u32) -> u32 {
    let a = x.wrapping_mul(0x8da6b343) ^ y.wrapping_mul(0xd8163841) ^ seed.wrapping_mul(0xcb1ab31f);
    let b = (a ^ (a >> 16)).wrapping_mul(0x7feb352d);
    b ^ (b >> 15)
}

pub fn hash_unit(x: u32, y: u32, seed: u32) -> f32 {
    (hash(x, y, seed) & 65535) as f32 / 65535.
}

#[derive(Clone, Copy)]
struct Axis {
    cell: i64,
    period: i64,
    t: f32,
}

impl Axis {
    fn new(uv: f64, period: u32) -> Self {
        let period = i64::from(period.max(1));
        let scaled = uv.rem_euclid(1.) * period as f64;
        Self {
            cell: scaled.floor() as i64,
            period,
            t: scaled.fract() as f32,
        }
    }

    fn index(self, offset: i32) -> u32 {
        (self.cell + i64::from(offset)).rem_euclid(self.period) as u32
    }
}

fn lattice(
    x: Axis,
    y: Axis,
    fade: impl Fn(f32) -> f32,
    corner: impl Fn(u32, u32, f32, f32) -> f32,
) -> f32 {
    let (a, b) = (fade(x.t), fade(y.t));
    let sample = |i, j| corner(x.index(i), y.index(j), x.t - i as f32, y.t - j as f32);
    let row = |j| sample(0, j) * (1. - a) + sample(1, j) * a;
    row(0) * (1. - b) + row(1) * b
}

/// Cubic-interpolated scalar lattice in [0, 1].
pub fn periodic_value(
    u: impl Into<f64>,
    v: impl Into<f64>,
    period_x: u32,
    period_y: u32,
    seed: u32,
) -> f32 {
    lattice(
        Axis::new(u.into(), period_x),
        Axis::new(v.into(), period_y),
        |t| t * t * (3. - 2. * t),
        |x, y, _, _| hash_unit(x, y, seed),
    )
}

/// Signed gradient noise with quintic fade and eight unit gradients.
pub fn periodic_gradient(
    u: impl Into<f64>,
    v: impl Into<f64>,
    period_x: u32,
    period_y: u32,
    seed: u32,
) -> f32 {
    lattice(
        Axis::new(u.into(), period_x),
        Axis::new(v.into(), period_y),
        |t| t * t * t * (t * (t * 6. - 15.) + 10.),
        |x, y, dx, dy| match hash(x, y, seed) & 7 {
            0 => dx,
            1 => -dx,
            2 => dy,
            3 => -dy,
            4 => (dx + dy) * FRAC_1_SQRT_2,
            5 => (dx - dy) * FRAC_1_SQRT_2,
            6 => (dy - dx) * FRAC_1_SQRT_2,
            _ => -(dx + dy) * FRAC_1_SQRT_2,
        },
    )
}

/// Integer lacunarity preserves cell alignment on both seams. Gain scales
/// successive amplitudes. Evaluation stops on period overflow or after 32 octaves.
#[derive(Debug, Clone, Copy)]
pub struct Fbm {
    pub octaves: u32,
    pub lacunarity: u32,
    pub gain: f32,
    pub period_x: u32,
    pub period_y: u32,
    pub seed: u32,
}

impl Fbm {
    fn sum(self, u: f64, v: f64, shape: impl Fn(f32) -> f32) -> f32 {
        let (mut px, mut py) = (self.period_x.max(1), self.period_y.max(1));
        let (mut total, mut scale, mut weight) = (0.0_f64, 0.0_f64, 1.0_f64);
        for octave in 0..self.octaves.min(32) {
            let n = periodic_gradient(u, v, px, py, self.seed.wrapping_add(octave));
            total += weight * f64::from(shape(n));
            scale += weight.abs();
            // Keep at most two f32-sized factors in the next weight. Rescaling
            // all three terms preserves the ratio and the sign of odd octaves.
            if weight.abs() > f64::from(f32::MAX) {
                total /= weight.abs();
                scale /= weight.abs();
                weight = weight.signum();
            }
            weight *= f64::from(self.gain);
            if weight == 0. || !weight.is_finite() {
                break;
            }
            let Some(x) = px.checked_mul(self.lacunarity.max(1)) else {
                break;
            };
            let Some(y) = py.checked_mul(self.lacunarity.max(1)) else {
                break;
            };
            (px, py) = (x, y);
        }
        if scale == 0. {
            0.
        } else {
            (total / scale) as f32
        }
    }
}

pub fn periodic_fbm(u: impl Into<f64>, v: impl Into<f64>, config: Fbm) -> f32 {
    config.sum(u.into(), v.into(), |x| x)
}

pub fn periodic_ridged_fbm(u: impl Into<f64>, v: impl Into<f64>, config: Fbm) -> f32 {
    config.sum(u.into(), v.into(), |x| (1. - x.abs()).powi(2))
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Worley {
    /// Distances in cell units, including periodic images of the same site.
    pub f1: f32,
    pub f2: f32,
    pub cell_id: u32,
}

impl Worley {
    pub fn edge_distance(self) -> f32 {
        self.f2 - self.f1
    }

    pub fn cell_value(self) -> f32 {
        (self.cell_id & 65535) as f32 / 65535.
    }
}

/// One jittered site per cell in [0.2, 0.8]². For distance d to the nearest
/// cell edge, both this cell and its neighbor across that edge have squared
/// distances at most (0.8+d)² + (0.8-d)² < (1.2+d)², the outer ring minimum.
pub fn periodic_worley(
    u: impl Into<f64>,
    v: impl Into<f64>,
    period_x: u32,
    period_y: u32,
    seed: u32,
) -> Worley {
    let (x, y) = (Axis::new(u.into(), period_x), Axis::new(v.into(), period_y));
    worley_neighborhood::<1>(x, y, seed)
}

fn worley_neighborhood<const R: i32>(x: Axis, y: Axis, seed: u32) -> Worley {
    let (mut first, mut second, mut cell_id) = (f32::INFINITY, f32::INFINITY, 0);
    for dy in -R..=R {
        for dx in -R..=R {
            let (cx, cy) = (x.index(dx), y.index(dy));
            let px = x.t - dx as f32 - 0.2 - 0.6 * hash_unit(cx, cy, seed);
            let py = y.t - dy as f32 - 0.2 - 0.6 * hash_unit(cx, cy, seed.wrapping_add(2));
            let d = px * px + py * py;
            if d < first {
                second = first;
                first = d;
                cell_id = hash(cx, cy, seed.wrapping_add(5));
            } else {
                second = second.min(d);
            }
        }
    }
    Worley {
        f1: first.sqrt(),
        f2: second.sqrt(),
        cell_id,
    }
}

#[test]
fn standard_gain_preserves_octave_accumulation_bits() {
    let (u, v) = (0.125, 0.375);
    for gain in [0.1, 0.5, 1., 1.7, 2.] {
        let config = Fbm {
            octaves: 32,
            lacunarity: 1,
            gain,
            period_x: 7,
            period_y: 11,
            seed: 42,
        };
        let (mut sum, mut ridge, mut scale, mut weight) = (0., 0., 0., 1.);
        for seed in 42..74 {
            let n = periodic_gradient(u, v, 7, 11, seed);
            sum += weight * f64::from(n);
            ridge += weight * f64::from((1. - n.abs()).powi(2));
            scale += weight;
            weight *= f64::from(gain);
        }
        assert_eq!(
            periodic_fbm(u, v, config).to_bits(),
            ((sum / scale) as f32).to_bits()
        );
        assert_eq!(
            periodic_ridged_fbm(u, v, config).to_bits(),
            ((ridge / scale) as f32).to_bits()
        );
    }
}

#[test]
fn extreme_gain_reaches_the_last_permitted_octave() {
    let (u, v) = (0.125, 0.375);
    for (octaves, lacunarity, last) in [(10, 1, 9), (40, 1, 31), (32, 3, 18)] {
        for gain in [f32::MAX, -f32::MAX] {
            let config = Fbm {
                octaves,
                lacunarity,
                gain,
                period_x: 7,
                period_y: 11,
                seed: u32::MAX,
            };
            let factor = lacunarity.pow(last);
            let n = periodic_gradient(
                u,
                v,
                7 * factor,
                11 * factor,
                config.seed.wrapping_add(last),
            );
            let sign = if last % 2 == 0 { 1. } else { gain.signum() };
            assert_eq!(periodic_fbm(u, v, config), sign * n);
            assert_eq!(
                periodic_ridged_fbm(u, v, config),
                sign * (1. - n.abs()).powi(2)
            );
        }
    }
}

#[test]
fn first_ring_matches_full_worley_search_bit_for_bit() {
    for (px, py) in [(0, 1), (1, 2), (2, 3), (7, 11), (u32::MAX, 31)] {
        for seed in [0, 1, 42, 0xdead_beef, u32::MAX] {
            for i in -32..=32 {
                for j in -32..=32 {
                    let (u, v) = (f64::from(i) / 32., f64::from(j) / 32.);
                    let expected =
                        worley_neighborhood::<2>(Axis::new(u, px), Axis::new(v, py), seed);
                    let actual = periodic_worley(u, v, px, py, seed);
                    let bits = |w: Worley| (w.f1.to_bits(), w.f2.to_bits(), w.cell_id);
                    assert_eq!(bits(actual), bits(expected));
                }
            }
        }
    }
}
