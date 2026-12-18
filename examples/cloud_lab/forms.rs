//! All families share a 10 × 7 × 10 modelling box. Y points up.
use nara::prelude::Vec3;
use std::f32::consts::TAU;

pub const CAPACITY: usize = 256;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Family {
    Cumulus,
    Cumulonimbus,
    Cirrus,
    Lenticular,
    Mammatus,
    Stratocumulus,
    Supercell,
    Sea,
}

#[repr(C)]
#[derive(Debug, Copy, Clone, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct Lobe {
    center: [f32; 4],
    radii: [f32; 4],
}

struct Random(u32);
impl Random {
    fn range(&mut self, low: f32, high: f32) -> f32 {
        self.0 = self.0.wrapping_mul(1664525).wrapping_add(1013904223);
        low + (high - low) * ((self.0 >> 8) as f32 / 16777216.)
    }
    fn jitter(&mut self, span: f32) -> f32 {
        self.range(-span, span)
    }
}

impl Family {
    pub const ALL: [Self; 8] = [
        Self::Cumulus,
        Self::Cumulonimbus,
        Self::Cirrus,
        Self::Lenticular,
        Self::Mammatus,
        Self::Stratocumulus,
        Self::Supercell,
        Self::Sea,
    ];
    // Focus height, orbit radius, pitch and extinction per modelling unit.
    pub fn profile(self) -> [f32; 4] {
        match self {
            Self::Cumulus => [0.22, 8.85, 0.13, 19.],
            Self::Cumulonimbus => [0.14, 11.15, 0.04, 21.],
            Self::Cirrus => [0., 7.65, 0.31, 3.4],
            Self::Lenticular => [0., 7., 0.08, 24.],
            Self::Mammatus => [0.3, 4.8, 0.35, 17.],
            Self::Stratocumulus => [0., 4.1, -0.36, 17.],
            Self::Supercell => [0.48, 9.45, 0.155, 24.],
            Self::Sea => [0.54, 4., -0.186, 16.],
        }
    }
    pub fn scaffold(self, seed: u32) -> Vec<Lobe> {
        let mut rng = Random(seed ^ 0x82a2_b175);
        let mut lobes = Vec::with_capacity(CAPACITY);
        let mut add = |x, y, z, rx, ry, rz| {
            let r = Vec3::new(rx, ry, rz);
            let limit = Vec3::new(4.98, 3.48, 4.98) - r;
            let p = Vec3::new(x, y, z).clamp(-limit, limit);
            lobes.push(Lobe {
                center: p
                    .extend((r.min_element() * 0.36).clamp(0.035, 0.14))
                    .to_array(),
                radii: r.extend(r.min_element()).to_array(),
            });
        };
        match self {
            Self::Cumulus => {
                // Unequal thermals rise from a common condensation level. Branch a
                // second generation of florets around each thermal's outer shell.
                add(0., -1.39, 0., 3.15, 0.62, 1.58);
                for i in 0..12 {
                    let x = (i as f32 - 5.5) * 0.51 + rng.jitter(0.18);
                    let z = rng.jitter(0.91);
                    let height =
                        0.75 + 3.4 * (-0.38 * (x + 0.55).powi(2)).exp() + rng.range(0., 0.82);
                    let r = rng.range(0.68, 1.08);
                    add(x, -1.83 + height * 0.5, z, r, height * 0.5, r);
                    for _ in 0..13 {
                        let a = rng.range(0., TAU);
                        let v = rng.range(-0.9, 1.);
                        let w = (1. - v * v).sqrt() * r;
                        let b = rng.range(0.24, 0.68);
                        add(
                            x + w * a.cos(),
                            -1.79 + height * (0.5 + v * 0.47),
                            z + w * a.sin(),
                            b,
                            b * rng.range(0.74, 1.31),
                            b,
                        );
                    }
                }
                for _ in 0..36 {
                    let a = rng.range(0., TAU);
                    let b = rng.range(0.15, 0.7);
                    add(
                        3.51 * a.cos() + rng.jitter(0.42),
                        -1.68 + rng.jitter(0.22),
                        1.72 * a.sin(),
                        b,
                        b * 0.49,
                        b * 0.86,
                    );
                }
            }
            Self::Cumulonimbus => {
                add(-0.6, -1.95, 0., 3.35, 0.78, 2.1);
                add(-0.86, -0.18, 0., 1.48, 2.68, 1.57);
                add(-0.64, 2.26, 0., 1.39, 0.79, 1.21);
                for _ in 0..130 {
                    let y = rng.range(-2.2, 2.2);
                    let a = rng.range(0., TAU);
                    let w = 1.17 + 0.13 * y * y + rng.jitter(0.32);
                    let r = rng.range(0.28, 0.76);
                    add(
                        -0.85 + 0.17 * y + w * a.cos(),
                        y,
                        w * a.sin(),
                        r,
                        1.43 * r,
                        r,
                    );
                }
                for _ in 0..58 {
                    let x = rng.range(-2.6, 3.33);
                    add(
                        x,
                        1.93 + 0.07 * x + rng.jitter(0.18),
                        rng.jitter(1.92),
                        rng.range(0.95, 1.82),
                        rng.range(0.19, 0.46),
                        0.77,
                    );
                }
            }
            Self::Cirrus => {
                for _ in 0..17 {
                    let x = rng.jitter(2.3);
                    let y = rng.jitter(1.33);
                    let z = rng.jitter(3.5);
                    let arc = rng.range(0.4, 1.4);
                    for j in 0..11 {
                        let t = j as f32 / 10.;
                        add(
                            x + 3.9 * t - 1.8,
                            y + arc * (t - t.powi(4)),
                            z + 0.94 * t,
                            0.93,
                            0.18 - 0.104 * t,
                            0.46 - 0.29 * t,
                        );
                    }
                }
            }
            Self::Lenticular => {
                let slant = rng.jitter(0.36);
                for i in 0..5 {
                    let h = i as f32 - 2.;
                    let r = 3.53 - 0.31 * h * h + rng.jitter(0.21);
                    for j in 0..36 {
                        let a = j as f32 * TAU / 36.;
                        add(
                            slant * h + r * 0.36 * a.cos(),
                            0.61 * h + 0.024 * a.sin(),
                            r * 0.25 * a.sin(),
                            r * 0.65,
                            0.225 + rng.jitter(0.018),
                            r * 0.47,
                        );
                    }
                }
            }
            Self::Mammatus => {
                add(0., 1.73, 0., 4.86, 0.99, 4.86);
                for i in 0..10 {
                    for j in 0..10 {
                        let x = (i as f32 - 4.5) * 0.88 + rng.jitter(0.21);
                        let z = (j as f32 - 4.5) * 0.86 + rng.jitter(0.17);
                        let h = rng.range(0.72, 1.79);
                        add(x, 1.45, z, 0.86, 0.53, 0.83);
                        add(x, 0.99, z, rng.range(0.39, 0.62), h, 0.53);
                    }
                }
            }
            Self::Stratocumulus | Self::Sea => {
                for i in 0..14 {
                    for j in 0..14 {
                        let x = (i as f32 - 6.5) * 0.7 + rng.jitter(0.29);
                        let z = (j as f32 - 6.5) * 0.72 + 0.25 * (x * 1.6).sin();
                        let r = rng.range(0.32, 0.81);
                        if self == Self::Sea {
                            let swell = 0.2 * (2.1 * z + x).cos() + 0.13 * (x - 1.3 * z).sin();
                            add(
                                x,
                                -0.36 + swell,
                                z,
                                r,
                                rng.range(0.34, 1.) * r + 0.2,
                                r * 0.89,
                            );
                        } else {
                            add(x, rng.jitter(0.16), z, r * 1.26, r * 0.53, r * 0.57);
                        }
                    }
                }
            }
            Self::Supercell => {
                add(0.28, 1.73, 0., 4.51, 0.89, 3.46);
                add(-0.24, 0., 0., 1.72, 2.11, 1.78);
                add(-0.72, -1.63, 0., 1.31, 0.68, 1.24);
                // Two helical inflow bands broaden as they feed the anvil.
                for i in 0..196 {
                    let t = i as f32 / 195.;
                    let a = t * TAU * 4.3;
                    let w = 0.88 + 2.6 * t + rng.jitter(0.15);
                    let r = rng.range(0.46, 0.91);
                    add(
                        -0.71 + t + w * a.cos(),
                        -1.93 + 3.83 * t + rng.jitter(0.1),
                        w * a.sin() * 0.89,
                        r * 1.38,
                        r * 0.51,
                        r * 1.17,
                    );
                }
            }
        }
        lobes
    }
}

#[test]
fn seeded_scaffolds_fit_the_bake() {
    for family in Family::ALL {
        for seed in [0, 42, 937, u32::MAX] {
            let lobes = family.scaffold(seed);
            assert_eq!(lobes, family.scaffold(seed));
            assert_ne!(lobes, family.scaffold(seed.wrapping_add(1)));
            assert!((160..=225).contains(&lobes.len()));
            for l in lobes {
                assert!(l.radii.iter().all(|r| r.is_finite() && *r > 0.));
                assert!(l.center.iter().all(|v| v.is_finite()));
                for (i, max) in [5., 3.5, 5.].iter().enumerate() {
                    assert!(l.center[i].abs() + l.radii[i] <= *max);
                }
            }
        }
    }
}
