use nara_asset::image::{
    AddressMode, FilterMode, ImageAsset, ImageColorSpace, ImageFormat, SamplerDescriptor,
    f16_to_f32,
};
use nara_core::{Color, Vec2, Vec3, Vec4};

pub(super) fn rgb(color: Color) -> Vec3 {
    Vec3::new(color.r, color.g, color.b)
}

pub(super) fn sample(image: &ImageAsset, uv: Vec2, sampler: SamplerDescriptor) -> Vec4 {
    let extent = image.extent();
    let wrap = |value: f32, mode| match mode {
        AddressMode::ClampToEdge => value.clamp(0.0, 1.0),
        AddressMode::Repeat => value.rem_euclid(1.0),
        AddressMode::MirrorRepeat => 1.0 - (value.rem_euclid(2.0) - 1.0).abs(),
    };
    let x = wrap(uv.x, sampler.address_mode_u) * extent.width as f32;
    let y = wrap(uv.y, sampler.address_mode_v) * extent.height as f32;
    let address = |i: i32, size: u32, mode| {
        let size = size as i32;
        if mode == AddressMode::Repeat {
            i.rem_euclid(size) as usize
        } else {
            i.clamp(0, size - 1) as usize
        }
    };
    let is_hdr = image.format() == ImageFormat::Rgba16Float;
    let texel = |x: i32, y: i32| {
        let x = address(x, extent.width, sampler.address_mode_u);
        let y = address(y, extent.height, sampler.address_mode_v);
        let bytes = image.pixels();
        if is_hdr {
            let index = (y * extent.width as usize + x) * 8;
            let r = f16_to_f32(u16::from_le_bytes([bytes[index], bytes[index + 1]]));
            let g = f16_to_f32(u16::from_le_bytes([bytes[index + 2], bytes[index + 3]]));
            let b = f16_to_f32(u16::from_le_bytes([bytes[index + 4], bytes[index + 5]]));
            let a = f16_to_f32(u16::from_le_bytes([bytes[index + 6], bytes[index + 7]]));
            return Vec4::new(r, g, b, a);
        }
        let index = (y * extent.width as usize + x) * 4;
        if image.color_space() == ImageColorSpace::Srgb {
            let color = Color::from_srgb_u8(
                bytes[index],
                bytes[index + 1],
                bytes[index + 2],
                bytes[index + 3],
            );
            rgb(color).extend(color.a)
        } else {
            Vec4::from_array(std::array::from_fn(|channel| {
                f32::from(bytes[index + channel]) / 255.0
            }))
        }
    };
    // Bake rays sample level zero. Filter in linear RGB and keep coverage in linear alpha.
    if sampler.mag_filter == FilterMode::Nearest {
        return texel(x.floor() as i32, y.floor() as i32);
    }
    let point = Vec2::new(x - 0.5, y - 0.5);
    let base = point.floor();
    let t = point - base;
    let (x, y) = (base.x as i32, base.y as i32);
    texel(x, y)
        .lerp(texel(x + 1, y), t.x)
        .lerp(texel(x, y + 1).lerp(texel(x + 1, y + 1), t.x), t.y)
}
