use super::{TreeParams, TreeSpecies3d, sin_cos_turns};
use crate::trees::{CANOPY_ALPHA_CUTOFF, color_vec};
use nara_asset::image::{
    ImageAsset, ImageAssetCreateError, ImageColorSpace, ImageExtent, ImageFlags, ImageFormat,
};
use nara_core::{DeterministicRng, Vec2, Vec3, Vec4};

const TEXTURE_SIZE: usize = 256;
const TEXTURE_EXTENT: ImageExtent = ImageExtent::new(TEXTURE_SIZE as u32, TEXTURE_SIZE as u32);

pub(in crate::trees) fn textures(
    params: &TreeParams,
) -> Result<[ImageAsset; 3], ImageAssetCreateError> {
    let rng = DeterministicRng::from_seed(params.seed);
    let (bark, normal) = bark_texels(params, rng.fork_label("bark texture").next_u32());
    let leaves = CanopyTexture::new(params).grow(rng.fork_label("canopy texture"));
    Ok([
        tree_image(bark, TextureKind::Albedo)?,
        tree_image(normal, TextureKind::Normal)?,
        tree_image(leaves, TextureKind::Cutout)?,
    ])
}

fn bark_texels(params: &TreeParams, seed: u32) -> (Vec<Vec4>, Vec<Vec4>) {
    use TreeSpecies3d::*;
    let size = TEXTURE_SIZE;
    let base = color_vec(params.bark_color).truncate();
    let mut height = Vec::with_capacity(size * size);
    let mut albedo = Vec::with_capacity(size * size);
    for y in 0..size {
        for x in 0..size {
            let uv = (Vec2::new(x as f32, y as f32) + 0.5) / size as f32;
            let warp = periodic_noise(uv, [7, 5], seed) - 0.5;
            let fiber = periodic_noise(uv, [47, 9], seed ^ 0x8f04_7a11);
            let grain = periodic_noise(uv, [96, 107], seed ^ 0x43e2_a9b3);
            let (relief, shade) = match params.species {
                Oak | Willow | Momiji => {
                    let furrow = fold(14.0 * uv.x + 1.1 * warp + 0.20 * fiber);
                    let plate = smooth(0.035, 0.53, furrow) * (0.77 + 0.23 * fiber);
                    (0.78 * plate, 0.19 + 0.92 * plate)
                }
                Pine | Sugi => {
                    let row = uv.y * 18.0 + warp * 0.66;
                    let col = uv.x * 10.0 + row.floor().rem_euclid(2.0) * 0.5 + warp * 0.46;
                    let plate = sin_cos_turns(col.rem_euclid(1.0) * 0.5).0
                        * sin_cos_turns(row.rem_euclid(1.0) * 0.5).0;
                    let scale = smooth(0.015, 0.72, plate) * (0.72 + 0.28 * fiber);
                    (0.64 * scale, 0.29 + 1.03 * scale)
                }
                Ash => {
                    let ridge = fold(uv.x * 24.0 + 0.62 * warp + 0.13 * fiber);
                    let crossgrain = 0.79 + 0.21 * fold(uv.y * 15.0 + uv.x * 9.0 + warp);
                    let ribs = smooth(0.0, 0.63, ridge) * crossgrain;
                    (0.50 * ribs, 0.37 + 0.85 * ribs)
                }
                Aspen | Birch => {
                    let slit = lenticel(uv, [11, 26], seed);
                    let paper = fold(uv.y * 5.0 + warp * 0.25);
                    (
                        0.19 * paper - 0.24 * slit,
                        0.91 + 0.20 * paper - 0.85 * slit,
                    )
                }
                Yamazakura => {
                    let band = smooth(0.10, 0.83, fold(uv.y * 12.0 + warp * 0.55));
                    let slit = lenticel(uv, [9, 19], seed);
                    (0.43 * band - 0.16 * slit, 0.31 + 0.58 * band + 0.15 * slit)
                }
            };
            height.push(relief + 0.08 * fiber + 0.045 * grain);
            albedo.push((base * (shade * (0.85 + 0.28 * grain))).extend(1.0));
        }
    }
    let mut normals = Vec::with_capacity(height.len());
    for y in 0..size {
        for x in 0..size {
            let west = (x + size - 1) % size;
            let north = (y + size - 1) % size;
            let dx = height[y * size + (x + 1) % size] - height[y * size + west];
            let dy = height[(y + 1) % size * size + x] - height[north * size + x];
            normals.push(Vec3::new(-3.0 * dx, -3.0 * dy, 1.0).extend(1.0));
        }
    }
    (albedo, normals)
}

fn fold(x: f32) -> f32 {
    1.0 - (2.0 * x.rem_euclid(1.0) - 1.0).abs()
}

fn smooth(lo: f32, hi: f32, x: f32) -> f32 {
    let t = ((x - lo) / (hi - lo)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn lattice(x: i32, y: i32, seed: u32) -> f32 {
    let mut hash =
        seed ^ (x as u32).wrapping_mul(0x85eb_ca6b) ^ (y as u32).wrapping_mul(0x9e37_79b9);
    hash = (hash ^ (hash >> 16)).wrapping_mul(0x7feb_352d);
    hash = (hash ^ (hash >> 15)).wrapping_mul(0x846c_a68b);
    ((hash ^ (hash >> 16)) >> 8) as f32 * (1.0 / 16_777_216.0)
}

fn periodic_noise(uv: Vec2, [nx, ny]: [i32; 2], seed: u32) -> f32 {
    let p = uv * Vec2::new(nx as f32, ny as f32);
    let floor = p.floor().as_ivec2();
    let fraction = p - p.floor();
    let blend = fraction * fraction * (Vec2::splat(3.0) - 2.0 * fraction);
    let sample = |x: i32, y: i32| {
        lattice(
            (floor.x + x).rem_euclid(nx),
            (floor.y + y).rem_euclid(ny),
            seed,
        )
    };
    let top = sample(0, 0) + blend.x * (sample(1, 0) - sample(0, 0));
    let bottom = sample(0, 1) + blend.x * (sample(1, 1) - sample(0, 1));
    top + (bottom - top) * blend.y
}

fn lenticel(uv: Vec2, [nx, ny]: [i32; 2], seed: u32) -> f32 {
    let p = uv * Vec2::new(nx as f32, ny as f32);
    let cell = p.floor();
    let mark = |offset| lattice(cell.x as i32, cell.y as i32, seed ^ offset);
    let center = Vec2::new(0.35 + 0.30 * mark(0x421), 0.20 + 0.60 * mark(0x148));
    let radii = Vec2::new(0.10 + 0.22 * mark(0x183), 0.055 + 0.11 * mark(0x509));
    let delta = (p - cell - center) / radii;
    (1.0 - smooth(0.32, 1.0, delta.length_squared())) * smooth(0.18, 0.73, mark(0xdb4))
}

struct CanopyTexture {
    pixels: Vec<Vec4>,
    species: TreeSpecies3d,
    leaf: Vec3,
    tip: Vec3,
}

impl CanopyTexture {
    fn new(params: &TreeParams) -> Self {
        let leaf = color_vec(params.leaf_color).truncate();
        let tip = color_vec(params.leaf_tip_color).truncate();
        Self {
            pixels: vec![leaf.lerp(tip, 0.38).extend(0.0); TEXTURE_SIZE * TEXTURE_SIZE],
            species: params.species,
            leaf,
            tip,
        }
    }

    fn grow(mut self, mut rng: DeterministicRng) -> Vec<Vec4> {
        let root = Vec2::new(128.0, 226.0);
        let pine = self.species.is_needle();
        for (x, y) in [(68.0, 66.0), (132.0, 25.0), (188.0, 74.0)] {
            let tip = Vec2::new(x + rng.range_f32(-9.0, 9.0), y + rng.range_f32(-7.0, 7.0));
            let start = root.lerp(tip, rng.range_f32(0.01, 0.25));
            let along = (tip - start).normalize();
            let across = Vec2::new(-along.y, along.x);
            let stem = self.leaf.lerp(self.tip, 0.15) * 0.67;
            self.stem(start, tip, if pine { 1.8 } else { 1.25 }, stem);
            let pairs = if pine { 12 } else { 5 };
            for pair in 0..pairs {
                let t = (pair as f32 + 0.75) / pairs as f32;
                for side in [-1.0, 1.0] {
                    let base = start.lerp(tip, t + rng.range_f32(-0.035, 0.035));
                    let direction = (along * rng.range_f32(0.36, 0.81) + across * side).normalize();
                    let length = rng.range_f32(34.0, 52.0) * (1.13 - 0.42 * t);
                    let shade = rng.range_f32(0.18, 0.69);
                    self.leaflet(base, direction, length, shade);
                }
            }
        }
        self.pixels
    }

    fn stem(&mut self, start: Vec2, end: Vec2, radius: f32, color: Vec3) {
        let line = end - start;
        self.paint((start + end) * 0.5, 0.5 * line.length() + radius, |p| {
            let along = ((p - start).dot(line) / line.length_squared()).clamp(0.0, 1.0);
            let distance = p.distance(start + line * along);
            color.extend((radius + 0.5 - distance).clamp(0.0, 1.0))
        });
    }

    fn leaflet(&mut self, base: Vec2, direction: Vec2, length: f32, shade: f32) {
        let leaf = self.leaf;
        let tip = self.tip;
        let species = self.species;
        self.paint(base + direction * (length * 0.5), length * 0.60, |p| {
            let d = p - base;
            let along = d.dot(direction);
            let side = direction.perp_dot(d);
            let t = (along / length).clamp(0.0, 1.0);
            let profile = 4.0 * t * (1.0 - t);
            let half_width = match species {
                TreeSpecies3d::Oak => {
                    length * 0.32 * profile.sqrt() * (0.79 + 0.21 * sin_cos_turns(t * 3.4).1)
                }
                TreeSpecies3d::Pine | TreeSpecies3d::Sugi => {
                    (0.9 + 0.028 * length) * (1.0 - t).sqrt()
                }
                TreeSpecies3d::Willow => length * 0.13 * profile.sqrt(),
                TreeSpecies3d::Momiji => {
                    length * 0.46 * profile.sqrt() * (0.70 + 0.30 * sin_cos_turns(t * 3.5).1)
                }
                TreeSpecies3d::Ash => length * 0.18 * profile * (0.93 + 0.07 * fold(t * 9.0)),
                _ => length * 0.38 * profile.sqrt() * (1.05 - 0.54 * t),
            };
            let edge = (half_width - side.abs()).min(along).min(length - along);
            let alpha = (edge + 0.5).clamp(0.0, 1.0);
            let midrib = (1.0 - smooth(0.05, 1.4, side.abs())) * (1.0 - t);
            let midtone = shade + t * 0.23 + 0.17 * midrib;
            let side_shade = if side > 0.0 { 1.0 } else { 0.83 };
            (leaf.lerp(tip, midtone) * side_shade).extend(alpha)
        });
    }

    fn paint(&mut self, center: Vec2, radius: f32, shape: impl Fn(Vec2) -> Vec4) {
        let start = (center - radius - 1.0).max(Vec2::ZERO).as_uvec2();
        let end = (center + radius + 1.0)
            .min(Vec2::splat(TEXTURE_SIZE as f32))
            .as_uvec2();
        for y in start.y..end.y {
            for x in start.x..end.x {
                let sample = shape(Vec2::new(x as f32 + 0.5, y as f32 + 0.5));
                let pixel = &mut self.pixels[y as usize * TEXTURE_SIZE + x as usize];
                if sample.w > 0.0 {
                    let behind = pixel.w * (1.0 - sample.w);
                    *pixel = ((sample.truncate() * sample.w + pixel.truncate() * behind)
                        / (sample.w + behind))
                        .extend(sample.w + behind);
                }
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TextureKind {
    Albedo,
    Normal,
    Cutout,
}

fn tree_image(
    mut texels: Vec<Vec4>,
    kind: TextureKind,
) -> Result<ImageAsset, ImageAssetCreateError> {
    let color_space = if kind == TextureKind::Normal {
        ImageColorSpace::Linear
    } else {
        ImageColorSpace::Srgb
    };
    let mut bytes = Vec::with_capacity(TEXTURE_SIZE * TEXTURE_SIZE * 16 / 3);
    let covered = |pixel: &&Vec4| pixel.w >= CANOPY_ALPHA_CUTOFF;
    let coverage = texels.iter().filter(covered).count() as f32 / texels.len() as f32;
    let mut size = TEXTURE_SIZE;
    loop {
        let alpha_scale = if kind == TextureKind::Cutout && size < TEXTURE_SIZE {
            cutout_alpha_scale(&texels, coverage)
        } else {
            1.0
        };
        for texel in &texels {
            let rgb = if kind == TextureKind::Normal {
                texel.truncate().normalize_or(Vec3::Z) * 0.5 + 0.5
            } else {
                Vec3::from_array(texel.truncate().to_array().map(linear_to_srgb))
            };
            bytes.extend(rgb.extend(texel.w * alpha_scale).to_array().map(unorm8));
        }
        if size == 1 {
            break;
        }
        let next = size / 2;
        for y in 0..next {
            for x in 0..next {
                let a = 2 * (y * size + x);
                let samples = [
                    texels[a],
                    texels[a + 1],
                    texels[a + size],
                    texels[a + size + 1],
                ];
                let average = samples.into_iter().sum::<Vec4>() * 0.25;
                texels[y * next + x] = if kind == TextureKind::Cutout && average.w > 0.0 {
                    let premultiplied = samples
                        .into_iter()
                        .map(|p| p.truncate() * p.w)
                        .sum::<Vec3>();
                    (premultiplied / (4.0 * average.w)).extend(average.w)
                } else {
                    average
                };
            }
        }
        texels.truncate(next * next);
        size = next;
    }
    let image = ImageAsset::with_mips(
        TEXTURE_EXTENT,
        ImageFormat::Rgba8,
        color_space,
        TEXTURE_EXTENT.mip_level_count(),
        bytes,
    )?;
    Ok(if kind == TextureKind::Normal {
        image.with_flags(ImageFlags::NORMAL_MAP)
    } else {
        image
    })
}

fn cutout_alpha_scale(texels: &[Vec4], coverage: f32) -> f32 {
    let target = ((coverage * texels.len() as f32).round() as usize).max(1);
    let (mut lo, mut hi) = (0.0, 4.0);
    for _ in 0..12 {
        let scale = (lo + hi) * 0.5;
        let count = texels
            .iter()
            .filter(|p| p.w * scale >= CANOPY_ALPHA_CUTOFF)
            .count();
        if count < target {
            lo = scale;
        } else {
            hi = scale;
        }
    }
    hi.clamp(0.72, 4.0)
}

fn linear_to_srgb(value: f32) -> f32 {
    let value = value.clamp(0.0, 1.0);
    if value <= 0.003_130_8 {
        12.92 * value
    } else {
        1.055 * value.powf(1.0 / 2.4) - 0.055
    }
}

fn unorm8(value: f32) -> u8 {
    (value.clamp(0.0, 1.0) * 255.0).round() as u8
}
