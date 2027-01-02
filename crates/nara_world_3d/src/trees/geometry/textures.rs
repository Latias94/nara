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
            // 2-octave periodic domain warp keeps every bark pattern seamlessly tileable
            // without introducing periodic horizontal ring striping.
            let warp_x = periodic_fbm(uv, [5, 3], seed ^ 0x1a7f_3c91) - 0.5;
            let warp_y = periodic_fbm(uv, [4, 4], seed ^ 0x62d9_5b47) - 0.5;
            let warped = Vec2::new(
                (uv.x + warp_x * 0.085).rem_euclid(1.0),
                (uv.y + warp_y * 0.065).rem_euclid(1.0),
            );
            let fiber = periodic_fbm(warped, [28, 6], seed ^ 0x8f04_7a11);
            let grain = periodic_noise(uv, [72, 24], seed ^ 0x43e2_a9b3);
            let mottle = periodic_fbm(uv, [6, 5], seed ^ 0x2c91_e40b);

            let (relief, shade, tint) = match params.species {
                Oak | Willow | Momiji => {
                    // Deep anastomosing vertical bark furrows and rugged plates.
                    let major = periodic_fbm(warped, [12, 3], seed ^ 0x51c3_8d21);
                    let ridge = 1.0 - (2.0 * major - 1.0).abs();
                    let fissure = smooth(0.08, 0.56, ridge);
                    let secondary = periodic_fbm(warped, [24, 5], seed ^ 0xa37b_1945);
                    let plate = fissure * (0.76 + 0.24 * secondary) * (0.84 + 0.16 * fiber);
                    let moss = smooth(0.74, 0.94, mottle) * (1.0 - fissure) * 0.08;
                    (
                        0.82 * plate,
                        0.36 + 0.86 * plate,
                        Vec3::ONE.lerp(Vec3::new(0.84, 0.94, 0.76), moss),
                    )
                }
                Pine | Sugi => {
                    // Vertically dominant fibrous bark strips / elongated irregular plates.
                    let strip_a = periodic_fbm(warped, [16, 3], seed ^ 0x39b1_7742);
                    let strip_b = periodic_fbm(
                        Vec2::new((warped.x + 0.17).rem_euclid(1.0), warped.y),
                        [10, 4],
                        seed ^ 0x714e_22a9,
                    );
                    let ridge = 1.0 - (2.0 * strip_a - 1.0).abs();
                    let plate = smooth(0.12, 0.70, ridge) * (0.58 + 0.42 * strip_b);
                    let break_crack = smooth(
                        0.20,
                        0.55,
                        periodic_fbm(warped, [14, 7], seed ^ 0x9912_4f03),
                    );
                    let scale = plate * (0.70 + 0.30 * break_crack) * (0.80 + 0.20 * fiber);
                    let warm =
                        Vec3::new(1.04, 0.98, 0.92).lerp(Vec3::new(0.88, 0.86, 0.84), mottle);
                    (0.72 * scale, 0.32 + 0.84 * scale, warm)
                }
                Ash => {
                    // Interlaced diamond-weave vertical ridges with periodic integer shear.
                    let s1 = Vec2::new((warped.x + warped.y).rem_euclid(1.0), warped.y);
                    let s2 = Vec2::new((warped.x - warped.y).rem_euclid(1.0), warped.y);
                    let d1 =
                        1.0 - (2.0 * periodic_fbm(s1, [14, 4], seed ^ 0x11c9_4a7d) - 1.0).abs();
                    let d2 =
                        1.0 - (2.0 * periodic_fbm(s2, [14, 4], seed ^ 0x6f28_91e3) - 1.0).abs();
                    let weave = smooth(0.15, 0.75, d1.max(d2)) * (0.76 + 0.24 * fiber);
                    (0.62 * weave, 0.38 + 0.78 * weave, Vec3::ONE)
                }
                Aspen | Birch => {
                    // Pale papery vertical grain with staggered sporadic lenticel dashes.
                    let paper = periodic_fbm(warped, [10, 3], seed ^ 0x24d1_88c5);
                    let peel = smooth(
                        0.55,
                        0.85,
                        periodic_fbm(warped, [18, 5], seed ^ 0x883b_4117),
                    );
                    let slit = staggered_lenticel(uv, [9, 19], seed ^ 0x5f32_71a1)
                        .max(staggered_lenticel(uv, [14, 29], seed ^ 0xb710_c82d) * 0.75);
                    let dark_patch = smooth(0.76, 0.94, mottle) * 0.38;
                    (
                        0.28 * paper + 0.14 * peel - 0.32 * slit,
                        (0.86 + 0.16 * paper - 0.68 * slit - dark_patch).clamp(0.16, 1.08),
                        Vec3::ONE.lerp(Vec3::new(0.86, 0.82, 0.75), dark_patch),
                    )
                }
                Yamazakura => {
                    // Satiny vertical cherry bark fibers + irregular staggered lenticels
                    // and gentle lichen mottling (zero horizontal sine banding).
                    let vertical = periodic_fbm(warped, [16, 3], seed ^ 0x41a8_9c25);
                    let furrow = 1.0 - (2.0 * vertical - 1.0).abs();
                    let bark_body = smooth(0.10, 0.78, furrow) * (0.76 + 0.24 * fiber);
                    let slit_big = staggered_lenticel(uv, [7, 15], seed ^ 0x73e1_29a4);
                    let slit_fine = staggered_lenticel(uv, [13, 27], seed ^ 0xc582_40f1);
                    let slit = (slit_big + 0.65 * slit_fine).clamp(0.0, 1.0);
                    let lichen = smooth(0.72, 0.93, mottle) * 0.16;
                    let tint = Vec3::new(1.02, 0.97, 0.95)
                        .lerp(Vec3::new(1.24, 1.06, 0.92), slit * 0.45)
                        .lerp(Vec3::new(0.82, 0.90, 0.80), lichen);
                    (
                        0.52 * bark_body + 0.22 * slit,
                        0.38 + 0.66 * bark_body + 0.14 * slit,
                        tint,
                    )
                }
            };
            height.push(relief + 0.12 * fiber + 0.05 * grain);
            albedo.push((base * tint * (shade * (0.88 + 0.24 * grain))).extend(1.0));
        }
    }
    // 3x3 periodic Sobel normal map for crisp, clean bark relief.
    let mut normals = Vec::with_capacity(height.len());
    let sample_h = |ix: usize, iy: usize| height[iy * size + ix];
    for y in 0..size {
        let ym = (y + size - 1) % size;
        let yp = (y + 1) % size;
        for x in 0..size {
            let xm = (x + size - 1) % size;
            let xp = (x + 1) % size;
            let gx = (sample_h(xp, ym) + 2.0 * sample_h(xp, y) + sample_h(xp, yp))
                - (sample_h(xm, ym) + 2.0 * sample_h(xm, y) + sample_h(xm, yp));
            let gy = (sample_h(xm, yp) + 2.0 * sample_h(x, yp) + sample_h(xp, yp))
                - (sample_h(xm, ym) + 2.0 * sample_h(x, ym) + sample_h(xp, ym));
            let n = Vec3::new(-2.4 * gx, -2.4 * gy, 1.0).normalize();
            normals.push(n.extend(1.0));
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

fn periodic_fbm(uv: Vec2, [nx, ny]: [i32; 2], seed: u32) -> f32 {
    let a = periodic_noise(uv, [nx, ny], seed);
    let b = periodic_noise(uv, [nx * 2, ny * 2], seed ^ 0x9e37_79b9);
    let c = periodic_noise(uv, [nx * 4, ny * 4], seed ^ 0x517c_c1b7);
    a * 0.57 + b * 0.29 + c * 0.14
}

fn staggered_lenticel(uv: Vec2, [nx, ny]: [i32; 2], seed: u32) -> f32 {
    let py = uv.y * ny as f32;
    let row = py.floor() as i32;
    let row_shift = lattice(row.rem_euclid(ny), 17, seed ^ 0x3b71) * 0.9;
    let px = (uv.x * nx as f32 + row_shift).rem_euclid(nx as f32);
    let cx = px.floor() as i32;
    let cy = row.rem_euclid(ny);
    let mark = |offset| lattice(cx.rem_euclid(nx), cy, seed ^ offset);
    if mark(0xdb4) < 0.42 {
        return 0.0;
    }
    let center = Vec2::new(0.28 + 0.44 * mark(0x421), 0.22 + 0.56 * mark(0x148));
    let radii = Vec2::new(0.14 + 0.20 * mark(0x183), 0.055 + 0.075 * mark(0x509));
    let local = Vec2::new(px - px.floor(), py - py.floor());
    let delta = (local - center) / radii;
    (1.0 - smooth(0.28, 1.0, delta.length_squared())) * smooth(0.42, 0.86, mark(0xdb4))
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
        use TreeSpecies3d::*;
        let center = Vec2::new(128.0, 128.0);
        let stem_color = self.leaf.lerp(self.tip, 0.14) * 0.62;

        // Subtle organic interior woody twigs connecting the puff core.
        let twig_root = Vec2::new(128.0 + rng.range_f32(-6.0, 6.0), 214.0);
        for &(tx, ty) in &[(78.0, 96.0), (128.0, 66.0), (178.0, 98.0)] {
            let tip = Vec2::new(
                tx + rng.range_f32(-10.0, 10.0),
                ty + rng.range_f32(-8.0, 8.0),
            );
            let mid = twig_root.lerp(tip, 0.5) + Vec2::new(rng.range_f32(-8.0, 8.0), 0.0);
            self.stem(twig_root, mid, 1.45, stem_color);
            self.stem(mid, tip, 1.05, stem_color);
        }

        // 3-depth-layer painterly botanical foliage puff (deep shadow core -> mid foliage -> sunlit tips)
        // kept strictly inside an organic card margin so edges never hard-clip on ClampToEdge.
        match self.species {
            Pine | Sugi => {
                // Dense feathery radial needle tufts in 3 depth tiers with strong seed margin.
                for (layer, (count, min_r, max_r, shade_lo, shade_hi, scale)) in [
                    (18usize, 8.0_f32, 56.0_f32, 0.04_f32, 0.24_f32, 1.18_f32),
                    (22, 20.0, 76.0, 0.28, 0.58, 1.10),
                    (17, 18.0, 80.0, 0.64, 0.96, 1.02),
                ]
                .into_iter()
                .enumerate()
                {
                    let base_turn = rng.next_f32_unit();
                    for i in 0..count {
                        let frac = (i as f32 + 0.5) / count as f32;
                        let turn = base_turn + i as f32 * 0.381_966 + rng.range_f32(-0.04, 0.04);
                        let (s, c) = sin_cos_turns(turn);
                        let radial_dir = Vec2::new(c, s);
                        let dist = min_r + (max_r - min_r) * frac.sqrt();
                        let tuft_origin = center
                            + radial_dir * dist
                            + Vec2::new(0.0, if layer == 2 { -6.0 } else { 2.0 });
                        let fan_dir =
                            (radial_dir * 0.8 + Vec2::new(0.0, -0.35)).normalize_or(radial_dir);
                        let shade = rng.range_f32(shade_lo, shade_hi);
                        self.needle_tuft(tuft_origin, fan_dir, 29.5 * scale, shade, &mut rng);
                    }
                }
            }
            Momiji => {
                // Layered palmate 5-7 lobed Japanese maple leaves.
                for (layer, (count, min_r, max_r, shade_lo, shade_hi, size_lo, size_hi)) in [
                    (
                        13usize, 8.0_f32, 50.0_f32, 0.05_f32, 0.25_f32, 40.0_f32, 52.0_f32,
                    ),
                    (16, 22.0, 72.0, 0.30, 0.62, 36.0, 46.0),
                    (12, 20.0, 74.0, 0.68, 0.98, 30.0, 40.0),
                ]
                .into_iter()
                .enumerate()
                {
                    let base_turn = rng.next_f32_unit();
                    for i in 0..count {
                        let frac = (i as f32 + 0.5) / count as f32;
                        let turn = base_turn + i as f32 * 0.381_966 + rng.range_f32(-0.05, 0.05);
                        let (s, c) = sin_cos_turns(turn);
                        let dir = Vec2::new(c, s);
                        let dist = min_r + (max_r - min_r) * frac.sqrt();
                        let origin = center
                            + dir * dist
                            + Vec2::new(0.0, if layer == 2 { -8.0 } else { 4.0 });
                        let heading = (dir
                            + Vec2::new(rng.range_f32(-0.3, 0.3), rng.range_f32(-0.3, 0.3)))
                        .normalize_or(dir);
                        let lobes = if (i + layer) % 3 == 0 { 7.0 } else { 5.0 };
                        let radius = rng.range_f32(size_lo, size_hi);
                        let shade = rng.range_f32(shade_lo, shade_hi);
                        self.palmate_maple_leaf(origin, heading, radius, lobes, shade);
                    }
                }
            }
            Willow => {
                // Cascading slender weeping sprays draping gracefully downward.
                for strand in 0..7 {
                    let x = 50.0 + strand as f32 * 26.0 + rng.range_f32(-5.0, 5.0);
                    let top = Vec2::new(x, 30.0 + ((strand as f32 - 3.0).abs() * 10.0));
                    let bot = Vec2::new(
                        x + rng.range_f32(-14.0, 14.0),
                        220.0 - ((strand as f32 - 3.0).abs() * 9.0),
                    );
                    self.stem(top, bot, 1.05, stem_color);
                    let along = (bot - top).normalize();
                    let across = Vec2::new(-along.y, along.x);
                    for pair in 0..9 {
                        let t = (pair as f32 + 0.5) / 9.0;
                        let base = top.lerp(bot, t);
                        for side in [-1.0_f32, 1.0] {
                            let dir = (along * 0.85 + across * (side * 0.52)).normalize();
                            let len = rng.range_f32(31.0, 45.0) * (1.05 - 0.22 * t);
                            let shade = (0.14 + 0.72 * (1.0 - t) + rng.range_f32(-0.12, 0.14))
                                .clamp(0.05, 0.98);
                            self.leaflet(base, dir, len, shade);
                        }
                    }
                }
            }
            _ => {
                // Broadleaf painterly puff (Yamazakura, Oak, Ash, Birch, Aspen):
                // 3 overlapping depth tiers of rosettes and botanical leaves.
                let (c0, c1, c2, len_scale) = match self.species {
                    Oak => (19usize, 24usize, 18usize, 1.24_f32),
                    Yamazakura => (20, 26, 19, 1.24),
                    Ash => (24, 30, 22, 1.34),
                    Birch | Aspen => (20, 26, 19, 1.18),
                    _ => (19, 24, 18, 1.22),
                };
                for (layer, (count, min_r, max_r, shade_lo, shade_hi, size_lo, size_hi)) in [
                    (
                        c0, 6.0_f32, 48.0_f32, 0.04_f32, 0.26_f32, 38.0_f32, 52.0_f32,
                    ),
                    (c1, 18.0, 70.0, 0.30, 0.64, 34.0, 46.0),
                    (c2, 16.0, 74.0, 0.68, 0.98, 28.0, 40.0),
                ]
                .into_iter()
                .enumerate()
                {
                    let base_turn = rng.next_f32_unit();
                    for i in 0..count {
                        let frac = (i as f32 + 0.5) / count as f32;
                        let turn = base_turn + i as f32 * 0.381_966 + rng.range_f32(-0.05, 0.05);
                        let (s, c) = sin_cos_turns(turn);
                        let dir = Vec2::new(c, s);
                        let dist = min_r + (max_r - min_r) * frac.sqrt();
                        let base = center
                            + dir * dist
                            + Vec2::new(0.0, if layer == 2 { -7.0 } else { 3.0 });
                        let jitter_dir = (dir
                            + Vec2::new(rng.range_f32(-0.35, 0.35), rng.range_f32(-0.35, 0.35)))
                        .normalize_or(dir);
                        let length = rng.range_f32(size_lo, size_hi) * len_scale;
                        let shade = rng.range_f32(shade_lo, shade_hi);
                        self.leaflet(
                            base - jitter_dir * (length * 0.24),
                            jitter_dir,
                            length,
                            shade,
                        );
                    }
                }
            }
        }
        // Deterministic safety floor so rare seeds never dip below the 0.31 coverage floor.
        for pass in 0..3 {
            let cov = quantized_coverage(&self.pixels);
            if cov >= 0.33 {
                break;
            }
            let base_turn = rng.next_f32_unit();
            for i in 0..8 {
                let turn = base_turn + i as f32 * 0.381_966 + pass as f32 * 0.13;
                let (s, c) = sin_cos_turns(turn);
                let dir = Vec2::new(c, s);
                let dist = 16.0 + (i as f32 / 8.0) * 44.0;
                let origin = center + dir * dist;
                let shade = rng.range_f32(0.35, 0.78);
                match self.species {
                    Pine | Sugi => self.needle_tuft(origin, dir, 30.0, shade, &mut rng),
                    Momiji => self.palmate_maple_leaf(origin, dir, 38.0, 5.0, shade),
                    _ => self.leaflet(origin - dir * 10.0, dir, 44.0, shade),
                }
            }
        }
        self.dilate_rgb_borders(10);
        self.pixels
    }

    fn needle_tuft(
        &mut self,
        origin: Vec2,
        axis: Vec2,
        length: f32,
        shade: f32,
        rng: &mut DeterministicRng,
    ) {
        let across = Vec2::new(-axis.y, axis.x);
        let needles = 9;
        for i in 0..needles {
            let spread = (i as f32 / (needles - 1) as f32) * 2.0 - 1.0;
            let dir = (axis * (1.0 - 0.30 * spread.abs()) + across * (spread * 0.92)).normalize();
            let len = length * (1.08 - 0.26 * spread.abs()) * rng.range_f32(0.84, 1.16);
            let s = (shade + rng.range_f32(-0.08, 0.12)).clamp(0.02, 0.98);
            self.needle(origin, dir, len, s);
        }
    }

    fn needle(&mut self, base: Vec2, direction: Vec2, length: f32, shade: f32) {
        let leaf = self.leaf;
        let tip = self.tip;
        self.paint(
            base + direction * (length * 0.5),
            length * 0.58 + 3.0,
            |p| {
                let d = p - base;
                let along = d.dot(direction);
                let side = direction.perp_dot(d);
                let t = (along / length).clamp(0.0, 1.0);
                // Slightly fuller painterly needle cluster width so mip 0..5 stay crisp.
                let half_width = (1.65 + 0.032 * length) * (1.0 - 0.72 * t).max(0.15).sqrt();
                let edge = (half_width - side.abs()).min(along).min(length - along);
                let alpha = (edge + 0.6).clamp(0.0, 1.0);
                let tone = (shade + 0.28 * t).clamp(0.0, 1.0);
                let side_shade = if side > 0.0 { 1.0 } else { 0.86 };
                (leaf.lerp(tip, tone) * side_shade).extend(alpha)
            },
        );
    }

    fn palmate_maple_leaf(
        &mut self,
        center: Vec2,
        heading: Vec2,
        radius: f32,
        lobes: f32,
        shade: f32,
    ) {
        let leaf = self.leaf;
        let tip = self.tip;
        let right = Vec2::new(-heading.y, heading.x);
        self.paint(center + heading * (radius * 0.12), radius * 1.12, |p| {
            let d = p - center;
            let x = d.dot(heading);
            let y = d.dot(right);
            let r = (x * x + y * y).sqrt();
            if r > radius * 1.05 {
                return Vec4::ZERO;
            }
            let angle = y.atan2(x); // 0 along heading, +/-PI at petiole notch
            let front = (1.0 - (angle.abs() / std::f32::consts::PI)).clamp(0.0, 1.0);
            // Carve petiole base notch and 5 or 7 pointed palmate maple lobes.
            let lobe_wave = (0.5 + 0.5 * (lobes * angle).cos()).powf(0.65);
            let notch = smooth(0.06, 0.24, front);
            let outer = radius * notch * (0.28 + 0.72 * lobe_wave) * (0.58 + 0.42 * front.sqrt());
            let edge = outer - r;
            let alpha = (edge + 0.6).clamp(0.0, 1.0);
            if alpha <= 0.0 {
                return Vec4::ZERO;
            }
            let radial_t = (r / outer.max(1.0)).clamp(0.0, 1.0);
            let vein = (0.5 + 0.5 * (lobes * angle).cos()).powf(6.0) * (1.0 - 0.55 * radial_t);
            let tone = (shade * 0.75 + radial_t * 0.30 + vein * 0.14).clamp(0.0, 1.0);
            let side_shade = if y >= 0.0 { 1.0 } else { 0.88 };
            (leaf.lerp(tip, tone) * side_shade).extend(alpha)
        });
    }

    fn stem(&mut self, start: Vec2, end: Vec2, radius: f32, color: Vec3) {
        let line = end - start;
        self.paint((start + end) * 0.5, 0.5 * line.length() + radius, |p| {
            let along = ((p - start).dot(line) / line.length_squared().max(1e-5)).clamp(0.0, 1.0);
            let distance = p.distance(start + line * along);
            color.extend((radius + 0.5 - distance).clamp(0.0, 1.0))
        });
    }

    fn leaflet(&mut self, base: Vec2, direction: Vec2, length: f32, shade: f32) {
        let leaf = self.leaf;
        let tip = self.tip;
        let species = self.species;
        self.paint(base + direction * (length * 0.5), length * 0.62, |p| {
            let d = p - base;
            let along = d.dot(direction);
            let side = direction.perp_dot(d);
            let t = (along / length).clamp(0.0, 1.0);
            let profile = 4.0 * t * (1.0 - t);
            let half_width = match species {
                TreeSpecies3d::Oak => {
                    length * 0.34 * profile.sqrt() * (0.76 + 0.24 * sin_cos_turns(t * 3.6).1)
                }
                TreeSpecies3d::Pine | TreeSpecies3d::Sugi => {
                    (1.5 + 0.030 * length) * (1.0 - t).sqrt()
                }
                TreeSpecies3d::Willow => length * 0.15 * profile.sqrt(),
                TreeSpecies3d::Momiji => {
                    length * 0.44 * profile.sqrt() * (0.70 + 0.30 * sin_cos_turns(t * 3.5).1)
                }
                TreeSpecies3d::Ash => length * 0.21 * profile * (0.92 + 0.08 * fold(t * 9.0)),
                TreeSpecies3d::Birch | TreeSpecies3d::Aspen => {
                    length * 0.40 * profile.sqrt() * (1.12 - 0.62 * t)
                }
                TreeSpecies3d::Yamazakura => {
                    length
                        * 0.36
                        * profile.sqrt()
                        * (1.04 - 0.46 * t)
                        * (0.95 + 0.05 * fold(t * 10.0))
                }
            };
            let edge = (half_width - side.abs()).min(along).min(length - along);
            let alpha = (edge + 0.55).clamp(0.0, 1.0);
            let midrib = (1.0 - smooth(0.05, 1.5, side.abs())) * (1.0 - t);
            let midtone = (shade + t * 0.24 + 0.14 * midrib).clamp(0.0, 1.0);
            let side_shade = if side > 0.0 { 1.0 } else { 0.85 };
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

    /// Dilate RGB outward across transparent pixels while keeping alpha untouched, eliminating
    /// dark or bright fringe halos under linear filtering and mip downsampling.
    fn dilate_rgb_borders(&mut self, passes: usize) {
        let size = TEXTURE_SIZE;
        let mut valid: Vec<bool> = self.pixels.iter().map(|p| p.w >= 0.25).collect();
        let mut next_rgb: Vec<Vec3> = self.pixels.iter().map(|p| p.truncate()).collect();
        let mut next_valid = valid.clone();
        for _ in 0..passes {
            let mut changed = false;
            for y in 0..size {
                for x in 0..size {
                    let idx = y * size + x;
                    if valid[idx] {
                        continue;
                    }
                    let mut sum = Vec3::ZERO;
                    let mut weight = 0.0_f32;
                    for dy in -1_i32..=1 {
                        let ny = y as i32 + dy;
                        if ny < 0 || ny >= size as i32 {
                            continue;
                        }
                        for dx in -1_i32..=1 {
                            if dx == 0 && dy == 0 {
                                continue;
                            }
                            let nx = x as i32 + dx;
                            if nx < 0 || nx >= size as i32 {
                                continue;
                            }
                            let nidx = ny as usize * size + nx as usize;
                            if valid[nidx] {
                                let w = if dx == 0 || dy == 0 { 1.0 } else { 0.707 };
                                let p = self.pixels[nidx];
                                let alpha_w = p.w.max(0.25) * w;
                                sum += p.truncate() * alpha_w;
                                weight += alpha_w;
                            }
                        }
                    }
                    if weight > 0.0 {
                        next_rgb[idx] = sum / weight;
                        next_valid[idx] = true;
                        changed = true;
                    }
                }
            }
            for i in 0..self.pixels.len() {
                if !valid[i] && next_valid[i] {
                    self.pixels[i] = next_rgb[i].extend(self.pixels[i].w);
                    valid[i] = true;
                }
            }
            if !changed {
                break;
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

fn cutout_alpha_u8_threshold() -> u8 {
    // Lowest u8 whose decoded unorm value `u8 / 255.0 >= CANOPY_ALPHA_CUTOFF` (108 for 0.42).
    (CANOPY_ALPHA_CUTOFF * 255.0).ceil() as u8
}

fn quantized_coverage(texels: &[Vec4]) -> f32 {
    let cutoff_u8 = cutout_alpha_u8_threshold();
    texels.iter().filter(|p| unorm8(p.w) >= cutoff_u8).count() as f32 / texels.len() as f32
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
    let coverage = quantized_coverage(&texels);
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
    let cutoff_u8 = cutout_alpha_u8_threshold();
    let max_alpha = texels.iter().map(|p| p.w).fold(0.0_f32, f32::max);
    if max_alpha <= 0.0 {
        return 1.0;
    }
    let target = ((coverage * texels.len() as f32).round() as usize).clamp(1, texels.len());
    // Ensure upper bound can always lift the brightest texel strictly above the quantized cutoff.
    let min_nonempty = (f32::from(cutoff_u8) + 0.25) / (255.0 * max_alpha);
    let mut lo = 0.0_f32;
    let mut hi = min_nonempty.max(4.0);
    for _ in 0..16 {
        let scale = (lo + hi) * 0.5;
        let count = texels
            .iter()
            .filter(|p| unorm8(p.w * scale) >= cutoff_u8)
            .count();
        if count < target {
            lo = scale;
        } else {
            hi = scale;
        }
    }
    let candidate = hi.clamp(0.72, hi.max(4.0));
    if texels.iter().any(|p| unorm8(p.w * candidate) >= cutoff_u8) {
        candidate
    } else {
        min_nonempty
    }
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
