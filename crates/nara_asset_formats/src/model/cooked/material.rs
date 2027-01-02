use nara_core::{Color, LinearRgb, Vec2};

use crate::{
    AlphaMode, BlendMode, TextureRef,
    image::{AddressMode, AnisotropyClamp, FilterMode, MipmapFilterMode, SamplerDescriptor},
    model::material::{
        CustomShaderBinding3d, CustomShaderParamValue3d, CustomShaderTexture3d, MToonDescriptor,
        MToonOutlineWidthMode, Material3dAsset, Material3dDescriptor, ShadingModel3d,
        TextureBinding3d, TextureUvSet, UvTransform2d,
    },
};

use super::{CookedModelAssetError, InvalidCooked, Reader, header, reserve, write_floats};

#[cfg(test)]
#[path = "../../../tests/unit/material_cooked.rs"]
mod tests;

const MAGIC: &[u8; 4] = b"NMAT";
const VERSION: u16 = 1;
const FLAG_USE_VERTEX_COLORS: u8 = 1 << 0;
const FLAG_SHARP_BILINEAR: u8 = 1 << 1;
const FLAG_HAS_CUSTOM_SHADER: u8 = 1 << 2;
const FLAG_VERTEX_ALPHA_AS_AO: u8 = 1 << 3;
const FLAG_INSTANCE_CUSTOM_X_AS_AO: u8 = 1 << 4;
const FLAG_HAS_BLOOM_CONTRIBUTION: u8 = 1 << 5;
const ALLOWED_MATERIAL_FLAGS: u8 = FLAG_HAS_CUSTOM_SHADER
    | FLAG_USE_VERTEX_COLORS
    | FLAG_SHARP_BILINEAR
    | FLAG_VERTEX_ALPHA_AS_AO
    | FLAG_INSTANCE_CUSTOM_X_AS_AO
    | FLAG_HAS_BLOOM_CONTRIBUTION;

impl Material3dAsset {
    /// Encodes NMAT v1 with a six-byte header (`NMAT` and a little-endian `u16` version)
    /// immediately followed by little-endian `f32` factors. Base material values come first,
    /// followed by clearcoat, sheen, transmission, IOR, volume, subsurface, anisotropy, and height.
    /// The material flags byte, alpha tag (0 opaque, 1 mask followed by a cutoff `f32`, 2 blend),
    /// double-sided boolean, and shading model tag (0 PBR, 1 unlit, 2 MToon) follow the factors.
    ///
    /// Fifteen texture options follow in descriptor order. Each starts with a 0/1 presence byte.
    /// A present texture holds a 32-byte product, a UV set tag (0 or 1), three filter tags (min,
    /// mag, mip), two address tags (U, V), an anisotropy clamp byte (1–16), and five `f32` values
    /// for the UV transform (offset XY, scale XY, rotation in radians). Filters are 0 nearest or
    /// 1 linear, and mip 2 samples only the base level. Addresses are 0 clamp, 1 repeat, and
    /// 2 mirror repeat. When the shading model tag is 2 (MToon), an optional MToon descriptor
    /// section follows immediately after the fifteen base texture slots, leaving PBR and unlit
    /// wire bytes bit-identical. Bit 2 appends the custom shader product, optional interface
    /// digest, sorted parameters and texture bindings after the native material sections.
    /// Bits 3 and 4 reserve vertex alpha and instance custom X for indirect occlusion.
    /// Bit 5 appends a trailing `f32` `bloom_contribution` factor when different from `1.0`.
    pub fn encode_cooked(&self) -> Result<Vec<u8>, CookedModelAssetError> {
        let descriptor = self.descriptor();
        let Color { r, g, b, a } = descriptor.base_color;
        let mut bytes = header(MAGIC, VERSION);
        write_floats(
            &mut bytes,
            [r, g, b, a, descriptor.metallic, descriptor.roughness],
        );
        write_floats(&mut bytes, descriptor.emissive.to_array());
        write_floats(
            &mut bytes,
            [descriptor.normal_scale, descriptor.occlusion_strength],
        );
        write_floats(
            &mut bytes,
            [
                descriptor.clearcoat_factor,
                descriptor.clearcoat_roughness,
                descriptor.clearcoat_normal_scale,
            ],
        );
        write_floats(&mut bytes, descriptor.sheen_color.to_array());
        write_floats(&mut bytes, [descriptor.sheen_roughness]);
        write_floats(
            &mut bytes,
            [
                descriptor.transmission_factor,
                descriptor.ior,
                descriptor.thickness_factor,
                descriptor.attenuation_distance,
            ],
        );
        write_floats(&mut bytes, descriptor.attenuation_color.to_array());
        write_floats(&mut bytes, [descriptor.subsurface_factor]);
        write_floats(&mut bytes, descriptor.subsurface_color.to_array());
        write_floats(
            &mut bytes,
            [
                descriptor.subsurface_radius,
                descriptor.anisotropy_strength,
                descriptor.anisotropy_rotation,
                descriptor.height_scale,
            ],
        );
        let has_bloom_contribution = descriptor.bloom_contribution != 1.0;
        let material_flags = (u8::from(descriptor.use_vertex_colors) * FLAG_USE_VERTEX_COLORS)
            | (u8::from(descriptor.vertex_alpha_as_ao) * FLAG_VERTEX_ALPHA_AS_AO)
            | (u8::from(descriptor.instance_custom_x_as_ao) * FLAG_INSTANCE_CUSTOM_X_AS_AO)
            | (u8::from(descriptor.sharp_bilinear) * FLAG_SHARP_BILINEAR)
            | (u8::from(descriptor.custom_shader.is_some()) * FLAG_HAS_CUSTOM_SHADER)
            | (u8::from(has_bloom_contribution) * FLAG_HAS_BLOOM_CONTRIBUTION);
        bytes.push(material_flags);
        match descriptor.alpha_mode {
            AlphaMode::Opaque => bytes.push(0),
            AlphaMode::Mask { cutoff } => {
                bytes.push(1);
                write_floats(&mut bytes, [cutoff]);
            }
            AlphaMode::Blend(BlendMode::Premultiplied) => bytes.push(2),
            AlphaMode::Blend(BlendMode::Straight) => bytes.push(3),
            AlphaMode::Blend(BlendMode::Additive) => bytes.push(4),
        }
        bytes.push(u8::from(descriptor.double_sided));
        bytes.push(match descriptor.shading_model {
            ShadingModel3d::Pbr => 0,
            ShadingModel3d::Unlit => 1,
            ShadingModel3d::MToon => 2,
        });
        for (_, texture) in descriptor.texture_slots() {
            bytes.push(u8::from(texture.is_some()));
            if let Some(texture) = texture {
                write_texture(&mut bytes, texture)?;
            }
        }
        if descriptor.shading_model == ShadingModel3d::MToon {
            reserve(&mut bytes, 1)?;
            bytes.push(u8::from(descriptor.mtoon.is_some()));
            if let Some(mtoon) = descriptor.mtoon.as_deref() {
                write_mtoon(&mut bytes, mtoon)?;
            }
        }
        if let Some(binding) = descriptor.custom_shader.as_deref() {
            write_custom(&mut bytes, binding)?;
        }
        if has_bloom_contribution {
            write_floats(&mut bytes, [descriptor.bloom_contribution]);
        }
        Ok(bytes)
    }

    /// Decodes one NMAT v1 material and validates its factors, UV transforms, samplers, and
    /// texture references.
    pub fn from_cooked(bytes: &[u8]) -> Result<Self, CookedModelAssetError> {
        let mut reader = Reader::open_version(bytes, MAGIC, VERSION)?;
        let [r, g, b, a, metallic, roughness] = reader.floats()?;
        let emissive = LinearRgb::from(reader.floats()?);
        let [normal_scale, occlusion_strength] = reader.floats()?;
        let [
            clearcoat_factor,
            clearcoat_roughness,
            clearcoat_normal_scale,
        ] = reader.floats()?;
        let sheen_color = LinearRgb::from(reader.floats()?);
        let [sheen_roughness] = reader.floats()?;
        let [
            transmission_factor,
            ior,
            thickness_factor,
            attenuation_distance,
        ] = reader.floats()?;
        let attenuation_color = LinearRgb::from(reader.floats()?);
        let [subsurface_factor] = reader.floats()?;
        let subsurface_color = LinearRgb::from(reader.floats()?);
        let [
            subsurface_radius,
            anisotropy_strength,
            anisotropy_rotation,
            height_scale,
        ] = reader.floats()?;
        let [material_flags] = reader.array()?;
        if material_flags & !ALLOWED_MATERIAL_FLAGS != 0 {
            return Err(InvalidCooked("unknown material flags"));
        }
        let use_vertex_colors = (material_flags & FLAG_USE_VERTEX_COLORS) != 0;
        let sharp_bilinear = (material_flags & FLAG_SHARP_BILINEAR) != 0;
        let alpha_mode = match reader.array()? {
            [0] => AlphaMode::Opaque,
            [1] => AlphaMode::Mask {
                cutoff: f32::from_le_bytes(reader.array()?),
            },
            [2] => AlphaMode::Blend(BlendMode::Premultiplied),
            [3] => AlphaMode::Blend(BlendMode::Straight),
            [4] => AlphaMode::Blend(BlendMode::Additive),
            _ => return Err(InvalidCooked("unknown alpha mode")),
        };
        let double_sided = reader.boolean()?;
        let shading_model = match reader.array()? {
            [0] => ShadingModel3d::Pbr,
            [1] => ShadingModel3d::Unlit,
            [2] => ShadingModel3d::MToon,
            _ => return Err(InvalidCooked("unknown shading model")),
        };
        let base_color_texture = reader.optional(read_texture)?;
        let metallic_roughness_texture = reader.optional(read_texture)?;
        let normal_texture = reader.optional(read_texture)?;
        let occlusion_texture = reader.optional(read_texture)?;
        let emissive_texture = reader.optional(read_texture)?;
        let clearcoat_texture = reader.optional(read_texture)?;
        let clearcoat_roughness_texture = reader.optional(read_texture)?;
        let clearcoat_normal_texture = reader.optional(read_texture)?;
        let sheen_color_texture = reader.optional(read_texture)?;
        let sheen_roughness_texture = reader.optional(read_texture)?;
        let transmission_texture = reader.optional(read_texture)?;
        let thickness_texture = reader.optional(read_texture)?;
        let subsurface_texture = reader.optional(read_texture)?;
        let anisotropy_texture = reader.optional(read_texture)?;
        let height_texture = reader.optional(read_texture)?;
        let mtoon = if shading_model == ShadingModel3d::MToon {
            reader.optional(read_mtoon)?.map(Box::new)
        } else {
            None
        };
        let custom_shader = if material_flags & FLAG_HAS_CUSTOM_SHADER != 0 {
            Some(Box::new(read_custom(&mut reader)?))
        } else {
            None
        };
        let bloom_contribution = if material_flags & FLAG_HAS_BLOOM_CONTRIBUTION != 0 {
            reader.float()?
        } else {
            1.0
        };
        let descriptor = Material3dDescriptor {
            shading_model,
            base_color: Color::rgba(r, g, b, a),
            metallic,
            roughness,
            emissive,
            normal_scale,
            occlusion_strength,
            alpha_mode,
            double_sided,
            clearcoat_factor,
            clearcoat_roughness,
            clearcoat_normal_scale,
            sheen_color,
            sheen_roughness,
            transmission_factor,
            ior,
            thickness_factor,
            attenuation_distance,
            attenuation_color,
            subsurface_factor,
            subsurface_color,
            subsurface_radius,
            anisotropy_strength,
            anisotropy_rotation,
            height_scale,
            use_vertex_colors,
            vertex_alpha_as_ao: material_flags & FLAG_VERTEX_ALPHA_AS_AO != 0,
            instance_custom_x_as_ao: material_flags & FLAG_INSTANCE_CUSTOM_X_AS_AO != 0,
            sharp_bilinear,
            bloom_contribution,
            base_color_texture,
            metallic_roughness_texture,
            normal_texture,
            occlusion_texture,
            emissive_texture,
            clearcoat_texture,
            clearcoat_roughness_texture,
            clearcoat_normal_texture,
            sheen_color_texture,
            sheen_roughness_texture,
            transmission_texture,
            thickness_texture,
            subsurface_texture,
            anisotropy_texture,
            height_texture,
            mtoon,
            custom_shader,
        };
        reader.finish()?;
        Ok(Self::new(descriptor)?)
    }
}

fn write_mtoon(bytes: &mut Vec<u8>, mtoon: &MToonDescriptor) -> Result<(), CookedModelAssetError> {
    reserve(bytes, 24 * size_of::<f32>() + 3 + 6)?;
    write_floats(bytes, mtoon.shade_color.to_array());
    write_floats(
        bytes,
        [
            mtoon.shading_shift,
            mtoon.shading_shift_scale,
            mtoon.shading_toony,
            mtoon.gi_equalization,
        ],
    );
    write_floats(bytes, mtoon.matcap_color.to_array());
    write_floats(bytes, mtoon.parametric_rim_color.to_array());
    write_floats(
        bytes,
        [
            mtoon.parametric_rim_fresnel_power,
            mtoon.parametric_rim_lift,
            mtoon.rim_lighting_mix,
        ],
    );
    bytes.push(match mtoon.outline_width_mode {
        MToonOutlineWidthMode::None => 0,
        MToonOutlineWidthMode::WorldCoordinates => 1,
        MToonOutlineWidthMode::ScreenCoordinates => 2,
    });
    write_floats(bytes, [mtoon.outline_width_factor]);
    write_floats(bytes, mtoon.outline_color.to_array());
    write_floats(
        bytes,
        [
            mtoon.outline_lighting_mix,
            mtoon.uv_animation_scroll_x_speed,
            mtoon.uv_animation_scroll_y_speed,
            mtoon.uv_animation_rotation_speed,
        ],
    );
    bytes.push(u8::from(mtoon.transparent_with_z_write));
    bytes.push(mtoon.render_queue_offset.to_le_bytes()[0]);
    for (_, texture) in mtoon.texture_slots() {
        reserve(bytes, 1)?;
        bytes.push(u8::from(texture.is_some()));
        if let Some(texture) = texture {
            write_texture(bytes, texture)?;
        }
    }
    Ok(())
}

fn read_mtoon(reader: &mut Reader<'_>) -> Result<MToonDescriptor, CookedModelAssetError> {
    let shade_color = LinearRgb::from(reader.floats()?);
    let [
        shading_shift,
        shading_shift_scale,
        shading_toony,
        gi_equalization,
    ] = reader.floats()?;
    let matcap_color = LinearRgb::from(reader.floats()?);
    let parametric_rim_color = LinearRgb::from(reader.floats()?);
    let [
        parametric_rim_fresnel_power,
        parametric_rim_lift,
        rim_lighting_mix,
    ] = reader.floats()?;
    let outline_width_mode = match reader.array()? {
        [0] => MToonOutlineWidthMode::None,
        [1] => MToonOutlineWidthMode::WorldCoordinates,
        [2] => MToonOutlineWidthMode::ScreenCoordinates,
        _ => return Err(InvalidCooked("unknown MToon outline width mode")),
    };
    let [outline_width_factor] = reader.floats()?;
    let outline_color = LinearRgb::from(reader.floats()?);
    let [
        outline_lighting_mix,
        uv_animation_scroll_x_speed,
        uv_animation_scroll_y_speed,
        uv_animation_rotation_speed,
    ] = reader.floats()?;
    let transparent_with_z_write = reader.boolean()?;
    let render_queue_offset = i8::from_le_bytes(reader.array()?);
    Ok(MToonDescriptor {
        shade_color,
        shading_shift,
        shading_shift_scale,
        shading_toony,
        gi_equalization,
        matcap_color,
        parametric_rim_color,
        parametric_rim_fresnel_power,
        parametric_rim_lift,
        rim_lighting_mix,
        outline_width_mode,
        outline_width_factor,
        outline_color,
        outline_lighting_mix,
        uv_animation_scroll_x_speed,
        uv_animation_scroll_y_speed,
        uv_animation_rotation_speed,
        transparent_with_z_write,
        render_queue_offset,
        shade_color_texture: reader.optional(read_texture)?,
        shading_shift_texture: reader.optional(read_texture)?,
        matcap_texture: reader.optional(read_texture)?,
        rim_texture: reader.optional(read_texture)?,
        outline_width_texture: reader.optional(read_texture)?,
        uv_animation_mask_texture: reader.optional(read_texture)?,
    })
}

fn write_texture(
    bytes: &mut Vec<u8>,
    texture: &TextureBinding3d,
) -> Result<(), CookedModelAssetError> {
    let sampler = texture.sampler;
    let product = texture.texture.product_ref().ok_or(InvalidCooked(
        "material textures must reference image products",
    ))?;
    bytes.extend_from_slice(&product.to_bytes());
    bytes.push(u8::from(texture.uv_set == TextureUvSet::Uv1));
    write_sampler(bytes, sampler);
    write_floats(bytes, texture.uv_transform.offset.to_array());
    write_floats(bytes, texture.uv_transform.scale.to_array());
    write_floats(bytes, [texture.uv_transform.rotation]);
    Ok(())
}

fn write_sampler(bytes: &mut Vec<u8>, sampler: SamplerDescriptor) {
    bytes.extend_from_slice(&[
        u8::from(sampler.min_filter == FilterMode::Linear),
        u8::from(sampler.mag_filter == FilterMode::Linear),
        sampler.mipmap_filter.tag(),
        address_tag(sampler.address_mode_u),
        address_tag(sampler.address_mode_v),
        sampler.anisotropy_clamp.get(),
    ]);
}

fn read_texture(reader: &mut Reader<'_>) -> Result<TextureBinding3d, CookedModelAssetError> {
    let image = reader.product()?;
    let [uv] = reader.array()?;
    let uv_set = match uv {
        0 => TextureUvSet::Uv0,
        1 => TextureUvSet::Uv1,
        _ => return Err(InvalidCooked("unknown texture UV set")),
    };
    Ok(TextureBinding3d {
        texture: TextureRef::product(image),
        uv_set,
        sampler: read_sampler(reader)?,
        uv_transform: UvTransform2d {
            offset: Vec2::from_array(reader.floats()?),
            scale: Vec2::from_array(reader.floats()?),
            rotation: f32::from_le_bytes(reader.array()?),
        },
    })
}

fn read_filter(tag: u8) -> Result<FilterMode, CookedModelAssetError> {
    [FilterMode::Nearest, FilterMode::Linear]
        .get(usize::from(tag))
        .copied()
        .ok_or(InvalidCooked("unknown sampler filter"))
}

fn address_tag(mode: AddressMode) -> u8 {
    match mode {
        AddressMode::ClampToEdge => 0,
        AddressMode::Repeat => 1,
        AddressMode::MirrorRepeat => 2,
    }
}

fn read_address(tag: u8) -> Result<AddressMode, CookedModelAssetError> {
    [
        AddressMode::ClampToEdge,
        AddressMode::Repeat,
        AddressMode::MirrorRepeat,
    ]
    .get(usize::from(tag))
    .copied()
    .ok_or(InvalidCooked("unknown sampler address mode"))
}

fn read_sampler(reader: &mut Reader<'_>) -> Result<SamplerDescriptor, CookedModelAssetError> {
    let [min, mag, mip, u, v, anisotropy] = reader.array()?;
    Ok(SamplerDescriptor {
        min_filter: read_filter(min)?,
        mag_filter: read_filter(mag)?,
        mipmap_filter: MipmapFilterMode::from_tag(mip)
            .ok_or(InvalidCooked("unknown mipmap filter"))?,
        address_mode_u: read_address(u)?,
        address_mode_v: read_address(v)?,
        anisotropy_clamp: AnisotropyClamp::new(anisotropy)
            .map_err(|_| InvalidCooked("invalid sampler anisotropy clamp"))?,
    })
}

// NMAT bit 2 appends this section after any native MToon data. Custom texture
// UV selection belongs to the shader. Only product identity and sampling are stored.
fn write_custom(
    bytes: &mut Vec<u8>,
    binding: &CustomShaderBinding3d,
) -> Result<(), CookedModelAssetError> {
    bytes.extend_from_slice(&binding.shader.to_bytes());
    bytes.push(u8::from(binding.interface_digest.is_some()));
    if let Some(digest) = binding.interface_digest {
        bytes.extend_from_slice(&digest)
    }
    bytes.extend_from_slice(&(binding.parameters.len() as u32).to_le_bytes());
    use CustomShaderParamValue3d as Param;
    for (name, value) in &binding.parameters {
        super::write_name(bytes, name)?;
        match *value {
            Param::F32(v) => {
                bytes.push(0);
                write_floats(bytes, [v]);
            }
            Param::I32(v) => {
                bytes.push(1);
                bytes.extend_from_slice(&v.to_le_bytes());
            }
            Param::U32(v) => {
                bytes.push(2);
                bytes.extend_from_slice(&v.to_le_bytes());
            }
            Param::Vec2(v) => {
                bytes.push(3);
                write_floats(bytes, v);
            }
            Param::Vec3(v) => {
                bytes.push(4);
                write_floats(bytes, v);
            }
            Param::Vec4(v) => {
                bytes.push(5);
                write_floats(bytes, v);
            }
        }
    }
    bytes.extend_from_slice(&(binding.textures.len() as u32).to_le_bytes());
    for t in &binding.textures {
        bytes.extend_from_slice(&t.slot.to_le_bytes());
        bytes.extend_from_slice(
            &t.texture
                .product_ref()
                .ok_or(InvalidCooked("custom texture requires an image product"))?
                .to_bytes(),
        );
        write_sampler(bytes, t.sampler);
    }
    Ok(())
}
fn read_custom(r: &mut Reader<'_>) -> Result<CustomShaderBinding3d, CookedModelAssetError> {
    let shader = r.product()?;
    let interface_digest = r.optional(|r| r.array())?;
    let count = r.count()?;
    if count > CustomShaderBinding3d::MAX_PARAMETERS {
        return Err(InvalidCooked("custom parameter count"));
    }
    let mut parameters = std::collections::BTreeMap::new();
    for _ in 0..count {
        let name =
            r.0.str_u16(255)
                .map_err(|_| InvalidCooked("custom parameter name"))?;
        use CustomShaderParamValue3d as Param;
        let value = match r.array()? {
            [0] => Param::F32(r.float()?),
            [1] => Param::I32(i32::from_le_bytes(r.array()?)),
            [2] => Param::U32(u32::from_le_bytes(r.array()?)),
            [3] => Param::Vec2(r.floats()?),
            [4] => Param::Vec3(r.floats()?),
            [5] => Param::Vec4(r.floats()?),
            _ => return Err(InvalidCooked("custom parameter type")),
        };
        if parameters.insert(name.to_owned(), value).is_some() {
            return Err(InvalidCooked("duplicate custom parameter"));
        }
    }
    let count = r.count()?;
    if count > CustomShaderBinding3d::MAX_TEXTURES {
        return Err(InvalidCooked("custom texture count"));
    }
    let mut textures = Vec::with_capacity(count);
    for _ in 0..count {
        textures.push(CustomShaderTexture3d {
            slot: u32::from_le_bytes(r.array()?),
            texture: TextureRef::product(r.product()?),
            sampler: read_sampler(r)?,
        })
    }
    Ok(CustomShaderBinding3d {
        shader,
        parameters,
        textures,
        interface_digest,
    })
}
