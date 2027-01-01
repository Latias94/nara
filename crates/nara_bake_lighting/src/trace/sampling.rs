use nara_core::{Vec2, Vec3};
use nara_render_data_3d::IrradianceSh3d;
use std::f32::consts::{PI, TAU};

pub(super) fn add_l1(coefficients: &mut [Vec3; 4], direction: Vec3, irradiance: Vec3) {
    // Real SH through L1, pre-multiplied by basis normalization at evaluation and
    // the Lambertian cosine kernel. The result evaluates as L0 + L1 · normal.
    coefficients[0] += irradiance * 0.25;
    for (band, axis) in coefficients[1..].iter_mut().zip(direction.to_array()) {
        *band += irradiance * (0.5 * axis);
    }
}

pub(super) fn add_cube(cube: &mut [Vec3; 6], direction: Vec3, irradiance: Vec3) {
    for (axis, cosine) in direction.to_array().into_iter().enumerate() {
        let face = axis * 2 + usize::from(cosine < 0.0);
        cube[face] += irradiance * cosine.abs();
    }
}

pub(super) fn sphere(uv: Vec2) -> Vec3 {
    let y = 1.0 - 2.0 * uv.x;
    let (sin, cos) = (TAU * uv.y).sin_cos();
    let r = (1.0 - y * y).max(0.0).sqrt();
    Vec3::new(r * cos, y, r * sin)
}

pub(super) fn project_radiance(sum: &mut [Vec3; 9], direction: Vec3, integrated: Vec3) {
    // The directional constructor applies another 1/PI after the cosine band weights.
    add_sh(
        sum,
        IrradianceSh3d::from_directional(direction, integrated * PI),
    );
}

pub(super) fn add_sh(sum: &mut [Vec3; 9], sh: IrradianceSh3d) {
    for (band, &rgb) in sum.iter_mut().zip(sh.coefficients()) {
        *band += Vec3::from_array(rgb);
    }
}

pub(super) fn offset(point: Vec3, normal: Vec3) -> Vec3 {
    Vec3::new(
        bias_coordinate(point.x, normal.x),
        bias_coordinate(point.y, normal.y),
        bias_coordinate(point.z, normal.z),
    )
}

fn bias_coordinate(position: f32, normal: f32) -> f32 {
    if normal == 0.0 {
        return position;
    }
    // Near zero, a few ULPs of the coordinate will not clear intersection roundoff.
    if position.abs() < 1.0 / 32.0 {
        return position + normal * (4.0 * f32::EPSILON);
    }
    let steps = (normal.abs() * 4.0).ceil() as u32;
    let bits = position.to_bits();
    let shifted = if position.is_sign_negative() == normal.is_sign_negative() {
        f32::from_bits(bits + steps)
    } else {
        f32::from_bits(bits - steps)
    };
    if shifted.is_finite() {
        shifted
    } else {
        position
    }
}

pub(super) fn hemisphere(normal: Vec3, sample: Vec2) -> Vec3 {
    let tangent = normal
        .cross(if normal.z.abs() < 0.9 {
            Vec3::Z
        } else {
            Vec3::Y
        })
        .normalize();
    let (sin, cos) = (TAU * sample.y).sin_cos();
    let r = sample.x.sqrt();
    tangent * (r * cos) + normal.cross(tangent) * (r * sin) + normal * (1.0 - sample.x).sqrt()
}

pub(super) struct Sampler {
    key: u64,
    bounce: u32,
    dimension: u32,
    scramble: u32,
}
impl Sampler {
    pub(super) fn new(texel: u64, sample: u32) -> Self {
        const SEED: u64 = 0x243f_6a88_85a3_08d3;
        let stream = mix(SEED ^ texel);
        let key = mix(stream ^ u64::from(sample));
        Self {
            key,
            bounce: 0,
            dimension: 0,
            scramble: stream as u32,
        }
    }
    pub(super) fn bounce(&mut self, bounce: u32) {
        self.bounce = bounce;
        self.dimension = 0;
    }
    pub(super) fn stratified(&mut self, sample: u32, count: u32) -> Vec2 {
        Vec2::new(
            (sample as f32 + self.next()) / count as f32,
            unit(sample.reverse_bits() ^ self.scramble),
        )
        .min(Vec2::splat(1.0 - f32::EPSILON))
    }

    pub(super) fn next(&mut self) -> f32 {
        let counter = (u64::from(self.bounce) << 32) | u64::from(self.dimension);
        self.dimension += 1;
        unit(mix(self.key ^ counter) as u32)
    }
    pub(super) fn pair(&mut self) -> Vec2 {
        Vec2::new(self.next(), self.next())
    }
}

fn unit(bits: u32) -> f32 {
    (bits >> 8) as f32 * (1.0 / 16_777_216.0)
}

fn mix(mut x: u64) -> u64 {
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}
