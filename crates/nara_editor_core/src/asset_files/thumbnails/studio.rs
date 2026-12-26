use nara_animation::{KeyframeValue, PropertyAnimationClip};
use nara_core::{Color, Vec2, Vec3};
use nara_sprite_anim::SpriteAnimationSet;
use serde::Deserialize;

use super::{AssetThumbnail, ImageAsset, ImageExtent, ImageFormat};

pub(super) const SIDE: usize = 64;
const TEAL: [u8; 3] = [94, 200, 191];
const GOLD: [u8; 3] = [227, 179, 65];

impl AssetThumbnail {
    pub(super) fn studio(caption: String) -> Self {
        let extent = ImageExtent::new(SIDE as u32, SIDE as u32);
        let mut rgba = Vec::with_capacity(SIDE * SIDE * 4);
        for y in 0..SIDE {
            for x in 0..SIDE {
                let light = (x / 8 + y / 8) % 2 == 1;
                rgba.extend_from_slice(if light {
                    &[35, 40, 49, 255]
                } else {
                    &[29, 33, 40, 255]
                });
            }
        }
        Self {
            source: extent,
            extent,
            rgba,
            caption,
        }
    }

    pub(super) fn put(&mut self, x: usize, y: usize, rgb: [u8; 3]) {
        let offset = (y * SIDE + x) * 4;
        self.rgba[offset..offset + 3].copy_from_slice(&rgb);
    }

    pub fn material(bytes: &[u8]) -> Self {
        Self::material_card(material_preview(bytes))
    }

    pub fn material2d(bytes: &[u8]) -> Self {
        use nara_render_data::{Material2dData, Material2dParameter};
        let mut preview = MaterialPreview::default();
        if let Some(data) = text(bytes).and_then(|source| Material2dData::from_ron(source).ok())
            && let Some(&Material2dParameter::Vec4([r, g, b, a])) = data.parameters().get("color")
        {
            preview.base_color = Color { r, g, b, a };
        }
        Self::material_card(preview)
    }

    fn material_card(material: MaterialPreview) -> Self {
        let Color { r, g, b, a } = material.base_color;
        let tint = Vec3::new(r, g, b).clamp(Vec3::ZERO, Vec3::ONE);
        let metal = material.metallic.clamp(0., 1.);
        let rough = material.roughness.clamp(0., 1.);
        let key = Vec3::new(-0.55, -0.68, 0.5).normalize();
        let halfway = (key + Vec3::Z).normalize();
        let power = 5. + 150. * (1. - rough).powi(2);
        let specular = Vec3::ONE.lerp(tint, metal) * (0.85 - rough * 0.58);
        let mut card = Self::studio("Material".into());
        for (i, pixel) in card.rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let x = i % SIDE;
            let y = i / SIDE;
            let p = Vec2::new(x as f32 - 31.5, y as f32 - 30.5) / 26.;
            let coverage = ((1. - p.length()) * 26. + 0.5).clamp(0., 1.);
            if coverage == 0. {
                continue;
            }
            let normal = p
                .extend((1. - p.length_squared()).max(0.).sqrt())
                .normalize();
            let diffuse = 0.14 + 0.86 * normal.dot(key).max(0.);
            let highlight = normal.dot(halfway).max(0.).powf(power);
            let rim = (1. - normal.z).powi(3) * Vec3::new(0.08, 0.17, 0.2);
            let lit = tint * diffuse * (1. - 0.55 * metal) + specular * highlight + rim;
            for (channel, linear) in pixel.iter_mut().zip(lit.to_array()) {
                let background = f32::from(*channel);
                let srgb = linear.clamp(0., 1.).sqrt() * 255.;
                *channel = (background + (srgb - background) * coverage * a.clamp(0., 1.)) as u8;
            }
        }
        card
    }

    pub fn animation(bytes: &[u8]) -> Self {
        let mut card = Self::studio("Anim".into());
        for y in (8..SIDE).step_by(12) {
            for x in 4..60 {
                card.put(x, y, [53, 62, 73]);
            }
        }
        let Some(clip) = text(bytes).and_then(|s| PropertyAnimationClip::from_ron(s).ok()) else {
            return card;
        };
        let count = clip.tracks().len();
        card.caption = format!("Anim · {count} track{}", if count == 1 { "" } else { "s" });
        let Some(track) = clip
            .tracks()
            .iter()
            .find(|t| numeric(&t.keyframes()[0].value).is_some())
        else {
            return card;
        };
        let duration = clip.duration();
        let values: [f64; 53] = std::array::from_fn(|i| {
            let time = duration.mul_f64(i as f64 / 52.);
            numeric(&track.sample(time)).unwrap_or_default()
        });
        let mut low = f64::INFINITY;
        let mut high = f64::NEG_INFINITY;
        let keys = track.keyframes().iter().filter_map(|k| numeric(&k.value));
        for v in values.into_iter().chain(keys) {
            low = low.min(v);
            high = high.max(v);
        }
        let ordinate = |v: f64| {
            if low == high {
                32
            } else {
                (54. - 44. * (v - low) / (high - low))
                    .round()
                    .clamp(10., 54.) as usize
            }
        };
        for (i, pair) in values.windows(2).enumerate() {
            let (a, b) = (ordinate(pair[0]), ordinate(pair[1]));
            let mid = a.midpoint(b);
            for y in a.min(b)..=a.max(b) {
                let x = i + 6 + usize::from(if a <= b { y > mid } else { y < mid });
                card.put(x, y, TEAL);
                card.put(x, y + 1, TEAL);
            }
        }
        for key in track.keyframes().iter().take(256) {
            let fraction = key.time.as_secs_f64() / duration.as_secs_f64().max(1e-9);
            let x = 6 + (52. * fraction.clamp(0., 1.)).round() as usize;
            let y = ordinate(numeric(&key.value).unwrap_or_default());
            for dy in 0usize..=6 {
                let half = 3 - dy.abs_diff(3);
                for dx in x - half..=x + half {
                    card.put(dx, y + dy - 3, GOLD);
                }
            }
        }
        card
    }

    pub fn flipbook(bytes: &[u8], atlas: Option<&ImageAsset>) -> Self {
        let set = text(bytes).and_then(|s| SpriteAnimationSet::from_ron(s).ok());
        let count: usize = set
            .iter()
            .flat_map(|s| s.clips())
            .map(|(_, c)| c.frames().len())
            .sum();
        let mut card = Self::studio(if count > 0 {
            format!("Flipbook · {count}f")
        } else {
            "Flipbook".into()
        });
        if let Some(atlas) = atlas
            && let Some((_, clip)) = set.as_ref().and_then(|s| s.clips().next())
            && let Some(frame) = clip.frames().first()
        {
            let region = frame.region();
            let decoded_atlas;
            let sampled_atlas = if atlas.format() == ImageFormat::Rgba8 {
                Some(atlas)
            } else if !atlas.format().is_hdr() {
                let mip = atlas.resident_base_mip();
                decoded_atlas =
                    nara_asset::image::decode_block_compressed_to_rgba8(atlas.format(), mip)
                        .ok()
                        .and_then(|rgba| {
                            ImageAsset::new(
                                mip.extent,
                                ImageFormat::Rgba8,
                                atlas.color_space(),
                                rgba,
                            )
                            .ok()
                        });
                decoded_atlas.as_ref()
            } else {
                None
            };
            if let Some(sampled_atlas) = sampled_atlas
                && card.crop(sampled_atlas, region.min, region.size)
            {
                return card;
            }
        }
        let bars = count.clamp(1, 12);
        for y in 10..54 {
            for x in 4..60 {
                let sprocket = (x + 1) % 7 < 4 && (12..16).contains(&(y % 36));
                let rgb = if sprocket {
                    [29, 33, 40]
                } else if !(18..46).contains(&y) || !(7..57).contains(&x) {
                    [124, 143, 160]
                } else if (11..53).contains(&x)
                    && (24..40).contains(&y)
                    && ((x - 11) * bars) % 42 < 42 - bars
                {
                    TEAL
                } else {
                    [39, 51, 61]
                };
                card.put(x, y, rgb);
            }
        }
        card
    }

    fn crop(&mut self, image: &ImageAsset, min: Vec2, size: Vec2) -> bool {
        let mip = image.resident_base_mip();
        let extent = mip.extent;
        let bounds = Vec2::new(extent.width as f32, extent.height as f32);
        let start = (min * bounds).round();
        let end = ((min + size) * bounds).round();
        if !start.cmpge(Vec2::ZERO).all() || !end.cmple(bounds).all() || !end.cmpgt(start).all() {
            return false;
        }
        let span = end - start;
        let scale = SIDE as f32 / span.max_element();
        let output = (span * scale)
            .round()
            .clamp(Vec2::ONE, Vec2::splat(SIDE as f32));
        let pad = (Vec2::splat(SIDE as f32) - output) * 0.5;
        for y in 0..output.y as usize {
            for x in 0..output.x as usize {
                let uv = (Vec2::new(x as f32, y as f32) + Vec2::splat(0.5)) / output;
                let p = (start + uv * span).min(end - Vec2::ONE);
                let src = (p.y as usize * extent.width as usize + p.x as usize) * 4;
                let dst = ((y + pad.y as usize) * SIDE + x + pad.x as usize) * 4;
                self.rgba[dst..dst + 4].copy_from_slice(&mip.bytes[src..src + 4]);
            }
        }
        true
    }
}

fn text(bytes: &[u8]) -> Option<&str> {
    if bytes.len() > 256 * 1024 {
        return None;
    }
    std::str::from_utf8(bytes).ok()
}

fn numeric(value: &KeyframeValue) -> Option<f64> {
    Some(match value {
        KeyframeValue::F32(v) => f64::from(*v),
        KeyframeValue::I64(v) => *v as f64,
        KeyframeValue::Vec2(v) => f64::from(v.x),
        KeyframeValue::Vec3(v) => f64::from(v.x),
        KeyframeValue::Vec4(v) => f64::from(v.x),
        KeyframeValue::Color(c) => f64::from(c.r),
        _ => return None,
    })
}

#[derive(Deserialize)]
#[serde(default)]
struct MaterialPreview {
    base_color: Color,
    metallic: f32,
    roughness: f32,
}

impl Default for MaterialPreview {
    fn default() -> Self {
        Self {
            base_color: Color::rgb(0.38, 0.56, 0.65),
            metallic: 0.,
            roughness: 0.45,
        }
    }
}

fn material_preview(bytes: &[u8]) -> MaterialPreview {
    let Some(source) = text(bytes).and_then(|s| s.find('(').map(|i| &s[i..])) else {
        return MaterialPreview::default();
    };
    if let Ok(material) = ron::from_str(source) {
        return material;
    }
    // Some 3D sources use a tuple instead of a named Color.
    let mut material = MaterialPreview::default();
    for field in source.split([',', '(']) {
        if let Some((name, value)) = field.split_once(':')
            && let Ok(number) = value.trim().trim_end_matches(')').parse::<f32>()
        {
            match name.trim() {
                "roughness" => material.roughness = number,
                "metallic" => material.metallic = number,
                _ => {}
            }
        }
    }
    if let Some((_, rest)) = source.split_once("base_color")
        && let Some((_, value)) = rest.split_once(':')
        && let Some(value) = value.trim().strip_prefix(['(', '['])
    {
        let mut channels = value
            .split([',', ')', ']'])
            .map(|s| s.trim().parse::<f32>());
        if let (Some(Ok(r)), Some(Ok(g)), Some(Ok(b))) =
            (channels.next(), channels.next(), channels.next())
        {
            material.base_color = Color::rgb(r, g, b);
        }
    }
    material
}
