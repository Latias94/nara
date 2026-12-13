use std::ops::{Add, Mul};

use crate::{Color, Vec3};

/// Linear-sRGB light or reflectance without an alpha channel. Radiance can exceed one.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct LinearRgb {
    pub r: f32,
    pub g: f32,
    pub b: f32,
}

impl LinearRgb {
    pub const BLACK: Self = Self::new(0.0, 0.0, 0.0);
    pub const WHITE: Self = Self::new(1.0, 1.0, 1.0);

    pub const fn new(r: f32, g: f32, b: f32) -> Self {
        Self { r, g, b }
    }

    pub const fn splat(value: f32) -> Self {
        Self::new(value, value, value)
    }

    pub const fn to_vec3(self) -> Vec3 {
        Vec3::new(self.r, self.g, self.b)
    }

    pub const fn to_array(self) -> [f32; 3] {
        [self.r, self.g, self.b]
    }

    pub fn is_finite(self) -> bool {
        self.to_vec3().is_finite()
    }

    pub fn map(self, mut map: impl FnMut(f32) -> f32) -> Self {
        Self::new(map(self.r), map(self.g), map(self.b))
    }

    pub fn lerp(self, other: Self, t: f32) -> Self {
        Self::from(self.to_vec3().lerp(other.to_vec3(), t))
    }
}

impl From<Color> for LinearRgb {
    fn from(color: Color) -> Self {
        Self::new(color.r, color.g, color.b)
    }
}

impl From<Vec3> for LinearRgb {
    fn from(value: Vec3) -> Self {
        Self::new(value.x, value.y, value.z)
    }
}

impl From<[f32; 3]> for LinearRgb {
    fn from([r, g, b]: [f32; 3]) -> Self {
        Self::new(r, g, b)
    }
}

impl Add for LinearRgb {
    type Output = Self;

    fn add(self, rhs: Self) -> Self {
        Self::from(self.to_vec3() + rhs.to_vec3())
    }
}

impl Mul<f32> for LinearRgb {
    type Output = Self;

    fn mul(self, rhs: f32) -> Self {
        self.map(|channel| channel * rhs)
    }
}

impl Mul for LinearRgb {
    type Output = Self;

    fn mul(self, rhs: Self) -> Self {
        Self::from(self.to_vec3() * rhs.to_vec3())
    }
}
