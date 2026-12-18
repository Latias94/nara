//! Spectral controls are linear RGB. Alpha carries a scalar where noted.
use nara::prelude::Vec3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Rig {
    Alpine,
    Silver,
    Dawn,
    Gold,
    Ember,
    Storm,
    Moon,
}

pub struct Lighting {
    pub angles: [f32; 2],
    pub zenith: [f32; 4],  // haze
    pub horizon: [f32; 4], // lining
    pub key: [f32; 4],     // shaft gain
    pub sky: [f32; 4],
    pub bounce: [f32; 4],
    pub shadow: [f32; 4],
}
impl Rig {
    pub const ALL: [Self; 7] = [
        Self::Alpine,
        Self::Silver,
        Self::Dawn,
        Self::Gold,
        Self::Ember,
        Self::Storm,
        Self::Moon,
    ];
    pub fn light(self) -> Lighting {
        let (angles, zenith, horizon, key, sky, bounce, shadow) = match self {
            Self::Alpine => (
                [62., 42.],
                [0.008, 0.106, 0.36, 0.65],
                [0.63, 1.04, 1.45, 0.55],
                [2.75, 2.72, 2.55, 0.72],
                [0.38, 0.64, 0.98, 0.],
                [0.14, 0.19, 0.29, 0.],
                [0.03, 0.052, 0.10, 0.],
            ),
            Self::Silver => (
                [-13., 21.],
                [0.016, 0.044, 0.091, 0.81],
                [0.25, 0.35, 0.49, 1.55],
                [2.22, 2.52, 2.89, 1.2],
                [0.27, 0.41, 0.63, 0.],
                [0.12, 0.15, 0.22, 0.],
                [0.022, 0.034, 0.062, 0.],
            ),
            Self::Dawn => (
                [-17., 4.5],
                [0.081, 0.088, 0.31, 1.25],
                [1.57, 0.59, 0.48, 0.74],
                [3.16, 1.31, 0.69, 0.68],
                [0.52, 0.42, 0.81, 0.],
                [0.32, 0.15, 0.23, 0.],
                [0.069, 0.042, 0.117, 0.],
            ),
            Self::Gold => (
                [39., 16.],
                [0.009, 0.05, 0.174, 0.86],
                [1.14, 0.63, 0.31, 0.93],
                [4.17, 2.05, 0.59, 1.14],
                [0.27, 0.36, 0.69, 0.],
                [0.17, 0.117, 0.18, 0.],
                [0.026, 0.031, 0.088, 0.],
            ),
            Self::Ember => (
                [-24., 2.],
                [0.028, 0.009, 0.061, 1.28],
                [1.39, 0.17, 0.033, 1.21],
                [5.2, 0.71, 0.133, 1.37],
                [0.31, 0.14, 0.32, 0.],
                [0.18, 0.043, 0.042, 0.],
                [0.038, 0.009, 0.039, 0.],
            ),
            Self::Storm => (
                [24., 15.],
                [0.006, 0.023, 0.048, 1.08],
                [0.33, 0.52, 0.51, 0.83],
                [2.42, 2.02, 1.19, 2.6],
                [0.105, 0.204, 0.28, 0.],
                [0.056, 0.084, 0.12, 0.],
                [0.009, 0.016, 0.031, 0.],
            ),
            Self::Moon => (
                [24., 19.],
                [0.001, 0.003, 0.023, 0.46],
                [0.031, 0.057, 0.163, 1.38],
                [0.24, 0.49, 0.83, 0.73],
                [0.042, 0.082, 0.22, 0.],
                [0.012, 0.021, 0.062, 0.],
                [0.002, 0.005, 0.019, 0.],
            ),
        };
        Lighting {
            angles: angles.map(f32::to_radians),
            zenith,
            horizon,
            key,
            sky,
            bounce,
            shadow,
        }
    }
}

pub fn direction([yaw, pitch]: [f32; 2]) -> Vec3 {
    Vec3::new(
        yaw.sin() * pitch.cos(),
        pitch.sin(),
        -yaw.cos() * pitch.cos(),
    )
}

#[test]
fn lights_are_finite_and_normalized() {
    for rig in Rig::ALL {
        let l = rig.light();
        assert!(direction(l.angles).is_normalized());
        for c in [l.zenith, l.horizon, l.key, l.sky, l.bounce, l.shadow] {
            assert!(c.into_iter().all(|v| v.is_finite() && v >= 0.));
        }
    }
}
