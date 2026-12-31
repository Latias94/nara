//! The palette, cut-stone height fields, and painted sprites are generated at startup.
use nara::prelude::*;

use super::DemoResult;

pub type Image = Handle<ImageAsset>;
type Pixel = [u8; 4];

pub const MASONRY_TEXELS: u32 = 32;
pub const ATLAS_TILE_COUNT: u32 = 8;
pub const DUAL_MASKS: [u8; 6] = [0, 1, 3, 9, 7, 15];
const CLEAR: Pixel = [0; 4];

#[derive(Clone, Copy)]
pub struct Surface {
    pub color: Image,
    pub normal: Image,
    pub specular_roughness: Image,
}

pub struct Art {
    pub masonry: Surface,
    pub rune_mask: Image,
    pub basalt: Surface,
    pub frieze: Surface,
    pub backdrop: Surface,
    pub arch: Surface,
    pub stele: Surface,
    pub explorer: Surface,
    pub lava: Image,
    pub flame: Image,
    pub silk: Image,
    pub white: Image,
    pub fern: Image,
}

impl Art {
    pub fn new(world: &mut World) -> DemoResult<Self> {
        let stride = MASONRY_TEXELS + 2;
        let atlas = |x: u32, y: u32| masonry(x / stride, unpad(x % stride), unpad(y));
        let masonry = surface(world, (ATLAS_TILE_COUNT * stride, stride), 0.98, atlas)?;
        let rune_mask = image(
            world,
            (ATLAS_TILE_COUNT * stride, stride),
            ImageColorSpace::Linear,
            |x, y| {
                let strength = match x / stride {
                    6 => atlas(x, y).0[3] / 3,
                    7 => atlas(x, y).0[3],
                    _ => 0,
                };
                [strength, 0, 0, 255]
            },
        )?;
        Ok(Self {
            masonry,
            rune_mask,
            basalt: surface(world, (768, 224), 1.2, basalt)?,
            frieze: surface(world, (1024, 96), 0.77, frieze)?,
            backdrop: surface(world, (768, 416), 0.65, backdrop)?,
            arch: surface(world, (224, 256), 0.92, arch)?,
            stele: surface(world, (128, 224), 1.5, stele)?,
            explorer: surface(world, (88, 88), 0.95, explorer)?,
            lava: image(world, (320, 112), ImageColorSpace::Srgb, lava)?,
            flame: image(world, (48, 72), ImageColorSpace::Srgb, flame)?,
            white: image(world, (1, 1), ImageColorSpace::Linear, |_, _| [255; 4])?,
            silk: image(world, (64, 16), ImageColorSpace::Linear, |x, y| {
                let rib = ((y as f32 + 0.56 * (x as f32 * 0.24).sin()) * 0.60).sin();
                let value = byte(121. + 83. * rib + 22. * grain(x as i32, y as i32));
                [value, value, value, 255]
            })?,
            fern: image(world, (44, 48), ImageColorSpace::Srgb, fern)?,
        })
    }
}

fn image(
    world: &mut World,
    (width, height): (u32, u32),
    space: ImageColorSpace,
    paint: impl Fn(u32, u32) -> Pixel,
) -> DemoResult<Image> {
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            rgba.extend(paint(x, y));
        }
    }
    Ok(add_asset(
        world,
        ImageAsset::new(
            ImageExtent::new(width, height),
            ImageFormat::Rgba8,
            space,
            rgba,
        )?,
    )?)
}

fn surface(
    world: &mut World,
    (width, height): (u32, u32),
    strength: f32,
    paint: impl Fn(u32, u32) -> (Pixel, f32),
) -> DemoResult<Surface> {
    let mut colors = Vec::with_capacity((width * height * 4) as usize);
    let mut heights = Vec::with_capacity((width * height) as usize);
    for y in 0..height {
        for x in 0..width {
            let (color, height) = paint(x, y);
            colors.extend(color);
            heights.push(height);
        }
    }
    let color = add_asset(
        world,
        ImageAsset::new(
            ImageExtent::new(width, height),
            ImageFormat::Rgba8,
            ImageColorSpace::Srgb,
            colors,
        )?,
    )?;
    let h = |x: u32, y: u32| heights[(y * width + x) as usize];
    let normal = image(world, (width, height), ImageColorSpace::Linear, |x, y| {
        // Texture rows descend, while tangent-space green points up.
        let dx = h(x.saturating_sub(1), y) - h((x + 1).min(width - 1), y);
        let dy = h(x, (y + 1).min(height - 1)) - h(x, y.saturating_sub(1));
        let n =
            Vec3::new(dx * strength, dy * strength, 1.).normalize() * 127.5 + Vec3::splat(127.5);
        [byte(n.x), byte(n.y), byte(n.z), 255]
    })?;
    // Raised mineral facets are smoother and more reflective than recessed mortar.
    let specular_roughness = image(world, (width, height), ImageColorSpace::Linear, |x, y| {
        let polish = (h(x, y) * 0.16 + 0.14 * grain(x as i32, y as i32)).clamp(0., 1.);
        let tint = 86. + 158. * polish;
        [
            byte(tint * 0.80),
            byte(tint * 0.93),
            byte(tint),
            byte(232. - 150. * polish),
        ]
    })?;
    Ok(Surface {
        color,
        normal,
        specular_roughness,
    })
}

fn byte(x: f32) -> u8 {
    x.clamp(0., 255.).round() as u8
}

fn paint(rgb: Vec3, alpha: f32) -> Pixel {
    [byte(rgb.x), byte(rgb.y), byte(rgb.z), byte(alpha * 255.)]
}

fn shade(rgb: [f32; 3], value: f32, alpha: f32) -> Pixel {
    paint(Vec3::from_array(rgb) * value, alpha)
}

pub fn grain(x: i32, y: i32) -> f32 {
    let mut n = (x as u32).wrapping_mul(0x9e37_79b9) ^ (y as u32).wrapping_mul(0x85eb_ca6b);
    n = (n ^ (n >> 16)).wrapping_mul(0x7feb_352d);
    n = (n ^ (n >> 15)).wrapping_mul(0x846c_a68b);
    ((n ^ (n >> 16)) >> 8) as f32 / 16_777_216.
}

fn mix(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

fn noise(p: Vec2) -> f32 {
    let i = p.floor().as_ivec2();
    let f = p - p.floor();
    let s = f * f * (Vec2::splat(3.) - 2. * f);
    let low = mix(grain(i.x, i.y), grain(i.x + 1, i.y), s.x);
    let high = mix(grain(i.x, i.y + 1), grain(i.x + 1, i.y + 1), s.x);
    mix(low, high, s.y)
}

fn mineral(p: Vec2) -> f32 {
    0.60 * noise(p * 0.046) + 0.28 * noise(p * 0.14 + Vec2::splat(28.)) + 0.12 * noise(p * 0.38)
}

fn coverage(distance: f32) -> f32 {
    (distance + 0.5).clamp(0., 1.)
}

fn unpad(p: u32) -> u32 {
    p.saturating_sub(1).min(MASONRY_TEXELS - 1)
}

fn masonry(tile: u32, x: u32, y: u32) -> (Pixel, f32) {
    let p = Vec2::new(x as f32 + 0.5, y as f32 + 0.5);
    let u = p / MASONRY_TEXELS as f32;
    let rough = mineral(p + Vec2::new(tile as f32 * 31., 34.));
    if tile >= 6 {
        let q = p - Vec2::splat(16.);
        let gem = q.x.abs() + q.y.abs() * 0.72;
        let strokes = (gem - 7.)
            .abs()
            .min((q.x.abs() + 0.7 * (q.y.abs() - 9.).abs() - 2.3).abs());
        let rune = coverage(0.91 - strokes).max(coverage(1.7 - gem)) * f32::from(gem < 10.5);
        let reach = (1. - q.x.abs() / 14.).max(0.).sqrt();
        let fringe = 1. + 12. * grain((x / 3) as i32, 36).powi(2);
        let strand = q.y + 4. - 1.5 * (q.x * 0.32).sin();
        let moss = coverage(2. * reach + strand)
            * coverage(fringe * reach - strand)
            * coverage(14. - q.x.abs())
            * (0.53 + 0.47 * grain(x as i32, y as i32));
        return if tile == 6 {
            (
                shade([76., 172., 114.], 0.66 + 0.42 * rough, moss),
                moss * 0.8,
            )
        } else {
            (shade([240., 210., 138.], 0.81 + 0.19 * rough, rune), rune)
        };
    }
    let mask = DUAL_MASKS[tile as usize];
    let corner = |i: u8| if mask & (1 << i) == 0 { -1_f32 } else { 1_f32 };
    let south = mix(corner(0), corner(1), u.x);
    let north = mix(corner(2), corner(3), u.x);
    let saddle = if mask == 9 {
        0.19 * (4. * u.x * (1. - u.x)) * (4. * u.y * (1. - u.y))
    } else {
        0.
    };
    let silhouette = (mix(north, south, u.y) - saddle) * 16. + (rough - 0.5) * 1.9;
    let row = (p.y / 16.).floor();
    let brick = (p.x + row * 13. + (rough - 0.5) * 2.).rem_euclid(32.);
    let bed = (p.y + (rough - 0.5) * 1.2).rem_euclid(16.);
    let mortar = brick.min(32. - brick).min(bed.min(16. - bed));
    let edge = silhouette.max(0.).min(mortar * 1.5);
    let bevel = (edge / 3.5).clamp(0., 1.);
    let fissure = (p.y - p.x * 0.52 - 3. * noise(p * 0.15)).abs();
    let cut = coverage(0.7 - fissure) * f32::from(rough > 0.53);
    let mica = f32::from(grain(x as i32 + tile as i32 * 61, y as i32) > 0.961);
    let warmth = 0.80 + 0.30 * rough + 0.11 * mica;
    let lip = coverage(1.45 - (edge - 2.35).abs());
    let rim = coverage(1.8 - (silhouette - 2.4).abs());
    let profile = 0.31 + 0.76 * bevel + 0.32 * lip + 0.42 * rim - 0.24 * cut;
    let moss = coverage(1.8 - mortar) * coverage((rough - 0.56) * 19.);
    let stone = Vec3::new(139., 119., 133.) * (warmth * profile);
    let rgb = stone.lerp(Vec3::new(61., 106., 79.), moss * 0.72);
    (
        paint(rgb, coverage(silhouette)),
        5.4 * bevel + lip + 1.6 * rim + rough * 1.8 - cut,
    )
}

fn basalt(x: u32, y: u32) -> (Pixel, f32) {
    let p = Vec2::new(x as f32, y as f32);
    let warp = noise(p * Vec2::new(0.018, 0.035));
    let strata = (p.y + 17. * warp + p.x * 0.077 + 3. * (p.x * 0.048).sin()).rem_euclid(26.);
    let crack = coverage(2.2 - strata.min(26. - strata));
    let grain = mineral(p * Vec2::new(0.75, 1.28));
    let angle = (p.x + 2.2 * p.y + 16. * noise(p * 0.06)).rem_euclid(104.);
    let slate = 0.62 + grain * 0.67 + (strata / 26.) * 0.15 - crack * 0.31;
    let ochre = Vec3::new(129., 96., 108.);
    let slate_rgb = Vec3::new(71., 82., 104.);
    let pigment = slate_rgb.lerp(ochre, 0.64 * warp) * (slate - 0.15 * coverage(2. - angle));
    (paint(pigment, 1.), grain * 2. + strata * 0.13 - 2. * crack)
}

fn frieze(x: u32, y: u32) -> (Pixel, f32) {
    let moss = y < 48;
    let v = (y % 48) as f32 / 47.;
    let p = Vec2::new(x as f32, (y % 48) as f32);
    let tuft = mineral(p * Vec2::new(1.5, 0.67));
    let crest = (1. - (v - 0.61 - (tuft - 0.5) * 0.47).abs() * 4.1).max(0.);
    let thread = f32::from(grain(x as i32, y as i32) > 0.94) * crest;
    let (rock, leaf) = if moss {
        ([52., 72., 73.], [92., 172., 124.])
    } else {
        ([62., 53., 72.], [146., 106., 114.])
    };
    let rgb = Vec3::from_array(rock).lerp(Vec3::from_array(leaf), crest * (0.45 + 0.55 * tuft));
    (
        paint(rgb * (0.76 + 0.42 * tuft + 0.30 * thread), 1.),
        2.8 * crest + 2.5 * tuft,
    )
}

fn backdrop(x: u32, y: u32) -> (Pixel, f32) {
    let p = Vec2::new(x as f32, y as f32);
    let rock = mineral(p * 0.73);
    let layers = (p.y * 0.10 + noise(p * 0.016) * 3.5 + (p.x * 0.007).sin()).sin();
    let boulder = noise(p * Vec2::new(0.010, 0.024));
    let vein = (layers.abs() * 3.2 - 0.65).clamp(0., 1.);
    let distant = (p.y / 416. - 0.38).abs();
    let level = (0.59 + rock * 0.51 + boulder * 0.21 - distant * 0.23) * (0.89 + 0.11 * vein);
    let mineral =
        Vec3::new(76., 70., 96.).lerp(Vec3::new(70., 91., 103.), (x as f32 / 768.).powi(2));
    (
        paint(mineral * level, 1.),
        rock * 1.5 + 2.1 * boulder + 0.42 * layers,
    )
}

// The cut arch uses the same scalar field for colored courses, bevels, and normal relief.
fn arch(x: u32, y: u32) -> (Pixel, f32) {
    let p = Vec2::new(x as f32 - 111.5, y as f32);
    let spring = 113.;
    let bulge = if p.y < spring {
        Vec2::new(p.x.abs() + 37., (spring - p.y) * 1.26).length() - 37.
    } else {
        p.x.abs()
    };
    let distance = (100. - bulge).min(bulge - 68.);
    let grime = mineral(p + Vec2::new(137., 44.));
    if distance < -0.7 {
        return (CLEAR, 0.);
    }
    let radial = if p.y < spring {
        (spring - p.y).atan2(p.x.abs() + 32.) * 97.
    } else {
        p.y - spring
    };
    let joint = (radial + 0.9 * grime).rem_euclid(17.);
    let lip = (distance / 4.).clamp(0., 1.);
    let course = (joint.min(17. - joint) / 2.).min(1.);
    let inlay = coverage(1.2 - (bulge - 78.).abs());
    let stone = Vec3::new(95., 90., 114.).lerp(Vec3::new(144., 126., 110.), inlay * 0.57);
    let light = 0.55 + 0.27 * grime + 0.24 * lip * course;
    (
        paint(stone * light, coverage(distance)),
        lip * 4.5 + course * 2. + inlay * 1.3 + grime,
    )
}

fn stele(x: u32, y: u32) -> (Pixel, f32) {
    let v = Vec2::new((x as f32 - 63.5) / 63.5, y as f32 / 223.);
    let width = (0.43 + v.y * 0.95).min(0.89) + 0.08 * f32::from(v.y > 0.85);
    let edge = (width - v.x.abs()) * 58.;
    let grain = mineral(Vec2::new(x as f32, y as f32));
    if edge < -1. {
        return (CLEAR, 0.);
    }
    let bevel = (edge / 9.).clamp(0., 1.);
    // A cosine crown gives the central differences a continuous sine slope.
    let drum = (v.x * std::f32::consts::FRAC_PI_2).cos();
    let rail = (edge - 8.).abs().min((edge - 13.).abs());
    let raised = coverage(1.25 - rail);
    let ribs = coverage(0.9 - ((v.x.abs() - 0.61) * 72.).abs()) * coverage((v.y - 0.28) * 100.);
    let band =
        coverage(1.6 - (v.y * 224. - 194.).abs()) + coverage(1.5 - (v.y * 224. - 204.).abs());
    let q = Vec2::new(v.x * 68., (v.y - 0.31) * 112.);
    let orbit = (q.length() - 22.).abs().min((q.length() - 17.5).abs());
    let needle = q.x.abs() + (q.y * 0.8).abs();
    let sign = coverage(0.94 - orbit).max(coverage(0.78 - (needle - 13.).abs()));
    let notch = coverage(1.1 - (q.x.abs() - 2.).abs()) * f32::from(q.y.abs() < 8.);
    let engraved = sign.max(notch);
    let pitting = (grain - 0.33).max(0.) * 23.;
    let stone = Vec3::new(137., 133., 141.) * (0.68 + 0.23 * bevel + 0.07 * ribs + 0.092 * drum);
    let trim = Vec3::new(163., 150., 120.);
    let rgb = (stone + pitting).lerp(trim, 0.52 * (raised + band).min(1.)) * (1. - 0.36 * engraved);
    // A deep neutral drum keeps the warm and cool response tied to the surface normals.
    let height = 22. * drum + 4. * bevel + 1.8 * raised + 2.2 * band + 1.4 * ribs - 3.4 * engraved
        + grain * 0.7;
    (paint(rgb, coverage(edge)), height)
}

fn ellipse(p: Vec2, center: (f32, f32), radius: (f32, f32)) -> f32 {
    let r = Vec2::from(radius);
    (1. - ((p - Vec2::from(center)) / r).length()) * r.min_element()
}

fn segment(p: Vec2, a: Vec2, b: Vec2) -> f32 {
    let d = b - a;
    (p - a - d * ((p - a).dot(d) / d.length_squared()).clamp(0., 1.)).length()
}

fn explorer(x: u32, y: u32) -> (Pixel, f32) {
    let p = Vec2::new(x as f32 - 43.5, 43.5 - y as f32);
    let hood = ellipse(p, (-2., 15.), (24., 23.));
    let visor = ellipse(p, (6., 13.), (16., 11.));
    let coat = ellipse(p, (-2., -13.), (17., 22.));
    let pack = ellipse(p, (-18., -8.), (10., 17.));
    let arm = 5.8 - segment(p, Vec2::new(9., -10.), Vec2::new(24., -4.));
    let boot = ellipse(p, (-9., -32.), (7., 5.)).max(ellipse(p, (9., -32.), (8., 5.)));
    let grain = mineral(p + Vec2::splat(67.));
    let outline = hood.max(coat).max(pack).max(arm).max(boot);
    let (base, rise) = if hood > 0.5 {
        if visor > 0.0 {
            let eye = ellipse(p, (11., 15.), (5., 2.1));
            let glint =
                coverage(0.65 - (p.y - 19. + (p.x - 9.) * 0.12).abs()) * f32::from(p.x > -1.);
            let glass = Vec3::new(25., 24., 43.).lerp(Vec3::new(255., 239., 174.), coverage(eye));
            (glass + Vec3::new(50., 39., 56.) * glint, 19. + hood * 0.3)
        } else {
            let seam = (p.x + 12. - 0.10 * (p.y - 13.).powi(2) / 12.).abs();
            let band = coverage(1.4 - (visor + 2.).abs()) + coverage(0.85 - seam);
            let wool =
                Vec3::new(191., 113., 66.).lerp(Vec3::new(255., 205., 120.), (band * 0.74).min(1.));
            (
                wool * (0.86 + 0.2 * grain + 0.13 * (p.y / 30.)),
                9. + hood * 0.87,
            )
        }
    } else if arm > 0. {
        (Vec3::new(181., 117., 83.), 9. + arm)
    } else if coat > 0.4 {
        let fold = 1.7 * (p.x * 0.33 + p.y * 0.15).sin();
        let belt = coverage(2.2 - (p.y + 18. + p.x * 0.15).abs());
        let cuff = coverage(1.0 - (coat - 2.).abs());
        let trim = Vec3::new(207., 159., 98.);
        let cloth = Vec3::new(113., 77., 116.) * (0.89 + 0.18 * grain + 0.06 * fold);
        (
            cloth.lerp(trim, (cuff + belt).min(1.) * 0.70),
            5. + coat * 0.9 + fold,
        )
    } else if boot > 0. {
        (
            Vec3::new(69., 52., 57.) + Vec3::splat(17. * coverage(1. - (p.y + 34.).abs())),
            boot * 1.6,
        )
    } else {
        let buckle = coverage(1. - (p.y + 1.).abs()) * coverage(pack);
        (
            Vec3::new(102., 71., 77.) + Vec3::splat(53. * buckle),
            4. + pack.max(0.),
        )
    };
    let ink = Vec3::new(27., 19., 32.);
    (
        paint(
            ink.lerp(base, (outline / 1.55).clamp(0., 1.)),
            coverage(outline),
        ),
        rise * (outline / 2.).clamp(0., 1.),
    )
}

fn lava(x: u32, y: u32) -> Pixel {
    let p = Vec2::new(x as f32, y as f32);
    let f = noise(p * Vec2::new(0.019, 0.086));
    let ribbons = ((p.y + 7. * f + 5. * (p.x * 0.042).sin()) * 0.29).sin();
    let veins = (noise(p * Vec2::new(0.046, 0.12)) - 0.5).abs();
    let rim = (1. - p.y / 22.).max(0.);
    let glow = (1. - veins * 13.).max(0.) * (0.44 + 0.56 * ribbons.abs());
    let clay = Vec3::new(155., 31., 31.).lerp(Vec3::new(239., 82., 37.), f);
    let honey = Vec3::new(255., 218., 115.);
    paint(clay.lerp(honey, (glow * 0.78 + rim * 0.78).min(1.)), 1.)
}

fn flame(x: u32, y: u32) -> Pixel {
    let v = (71 - y) as f32 / 71.;
    let p = (x as f32 - 23.5) / 23.5;
    let curl = (v * 9.).sin() * v * 0.44 + v.powi(3) * 0.27;
    let main = 0.63 * (1. - v).powf(0.65) * (v * 7.).min(1.) - (p - curl).abs();
    let tongue = 0.25 * (1. - v).max(0.) - (p + 0.38 - 0.12 * (v * 11.).sin()).abs() - v * 0.11;
    let alpha = coverage(main.max(tongue) * 24.);
    let inner = (main * 2.9 - v * 0.49).clamp(0., 1.);
    paint(
        Vec3::new(238., 78., 38.).lerp(Vec3::new(255., 239., 154.), inner),
        alpha,
    )
}

fn fern(x: u32, y: u32) -> Pixel {
    let p = Vec2::new(x as f32 - 21.5, 46. - y as f32);
    let mut distance = -4_f32;
    for (lean, height) in [(-0.62_f32, 30.), (-0.22, 40.), (0.32, 44.), (0.57, 29.)] {
        let t = (p.y / height).clamp(0., 1.);
        let spine = lean * t.powf(1.6) * 26.;
        let node = p.y.rem_euclid(7.) - 3.5;
        let reach = (t * 11.).min((1. - t) * 15.);
        let x = (p.x - spine).abs();
        let leaf = (1.9 - (node + x * 0.61).abs()) * (1. - t * 0.45);
        if p.y > 0. && p.y < height {
            distance = distance.max((reach - x).min(leaf).max(0.78 - x));
        }
    }
    let light = 0.65 + 0.23 * (p.y / 44.) + 0.23 * grain(x as i32, y as i32);
    shade([106., 166., 105.], light, coverage(distance))
}
