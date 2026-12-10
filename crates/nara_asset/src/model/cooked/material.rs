use nara_core::{Color, Vec2, Vec3};

use crate::{
    image::{AddressMode, AnisotropyClamp, FilterMode, MipmapFilterMode, SamplerDescriptor},
    model::material::{
        Material3dAsset, Material3dDescriptor, MaterialAlphaMode, MaterialTexture, ShadingModel3d,
        TextureUvSet, UvTransform2d,
    },
};

use super::{CookedModelAssetError, InvalidCooked, Reader, header, write_floats};

#[cfg(test)]
#[path = "../../../tests/unit/material_cooked.rs"]
mod tests;

const MAGIC: &[u8; 4] = b"NMAT";
const VERSION: u16 = 1;
// The marker encodes a NaN in the old base-color R field, which only accepted finite values.
const TIER2_LAYOUT: [u8; 4] = [b'T', b'2', 0xc0, 0x7f];

impl Material3dAsset {
    /// Encodes NMAT v1 with a four-byte Tier-2 layout marker after the little-endian `u16`
    /// version. The little-endian `f32` factors start with base material values, followed by
    /// transmission, IOR, volume, subsurface, anisotropy, and height. The vertex-color flag, alpha tag (0 opaque,
    /// 1 mask followed by a cutoff `f32`, 2 blend), double-sided boolean, and shading model tag
    /// (0 PBR, 1 unlit) follow the factors.
    ///
    /// Fifteen texture options follow in descriptor order. Each starts with a 0/1 presence byte.
    /// A present texture holds a 32-byte product, a UV set tag (0 or 1), three filter tags (min,
    /// mag, mip), two address tags (U, V), an anisotropy clamp byte (1–16), and five `f32` values
    /// for the UV transform (offset XY, scale XY, rotation in radians). Filters are 0 nearest or
    /// 1 linear, and mip 2 samples only the base level. Addresses are 0 clamp, 1 repeat, and
    /// 2 mirror repeat.
    pub fn encode_cooked(&self) -> Result<Vec<u8>, CookedModelAssetError> {
        let descriptor = self.descriptor();
        let Color { r, g, b, a } = descriptor.base_color;
        let mut bytes = header(MAGIC, VERSION);
        bytes.extend_from_slice(&TIER2_LAYOUT);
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
        bytes.push(u8::from(descriptor.use_vertex_colors));
        match descriptor.alpha_mode {
            MaterialAlphaMode::Opaque => bytes.push(0),
            MaterialAlphaMode::Mask { cutoff } => {
                bytes.push(1);
                write_floats(&mut bytes, [cutoff]);
            }
            MaterialAlphaMode::Blend => bytes.push(2),
        }
        bytes.push(u8::from(descriptor.double_sided));
        bytes.push(match descriptor.shading_model {
            ShadingModel3d::Pbr => 0,
            ShadingModel3d::Unlit => 1,
        });
        for (_, texture) in descriptor.texture_slots() {
            bytes.push(u8::from(texture.is_some()));
            if let Some(texture) = texture {
                write_texture(&mut bytes, texture);
            }
        }
        Ok(bytes)
    }

    /// Decodes one NMAT v1 material and validates its factors, UV transforms, samplers, and
    /// texture references.
    pub fn from_cooked(bytes: &[u8]) -> Result<Self, CookedModelAssetError> {
        let mut reader = Reader::open_version(bytes, MAGIC, VERSION)?;
        if reader.array()? != TIER2_LAYOUT {
            return Err(CookedModelAssetError::IncompatibleMaterialLayout);
        }
        let [r, g, b, a, metallic, roughness] = reader.floats()?;
        let emissive = Vec3::from_array(reader.floats()?);
        let [normal_scale, occlusion_strength] = reader.floats()?;
        let [
            clearcoat_factor,
            clearcoat_roughness,
            clearcoat_normal_scale,
        ] = reader.floats()?;
        let sheen_color = Vec3::from_array(reader.floats()?);
        let [sheen_roughness] = reader.floats()?;
        let [
            transmission_factor,
            ior,
            thickness_factor,
            attenuation_distance,
        ] = reader.floats()?;
        let attenuation_color = Vec3::from_array(reader.floats()?);
        let [subsurface_factor] = reader.floats()?;
        let subsurface_color = Vec3::from_array(reader.floats()?);
        let [
            subsurface_radius,
            anisotropy_strength,
            anisotropy_rotation,
            height_scale,
        ] = reader.floats()?;
        let use_vertex_colors = reader.boolean()?;
        let alpha_mode = match reader.array()? {
            [0] => MaterialAlphaMode::Opaque,
            [1] => MaterialAlphaMode::Mask {
                cutoff: f32::from_le_bytes(reader.array()?),
            },
            [2] => MaterialAlphaMode::Blend,
            _ => return Err(InvalidCooked("unknown alpha mode")),
        };
        let double_sided = reader.boolean()?;
        let shading_model = match reader.array()? {
            [0] => ShadingModel3d::Pbr,
            [1] => ShadingModel3d::Unlit,
            _ => return Err(InvalidCooked("unknown shading model")),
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
            base_color_texture: reader.optional(read_texture)?,
            metallic_roughness_texture: reader.optional(read_texture)?,
            normal_texture: reader.optional(read_texture)?,
            occlusion_texture: reader.optional(read_texture)?,
            emissive_texture: reader.optional(read_texture)?,
            clearcoat_texture: reader.optional(read_texture)?,
            clearcoat_roughness_texture: reader.optional(read_texture)?,
            clearcoat_normal_texture: reader.optional(read_texture)?,
            sheen_color_texture: reader.optional(read_texture)?,
            sheen_roughness_texture: reader.optional(read_texture)?,
            transmission_texture: reader.optional(read_texture)?,
            thickness_texture: reader.optional(read_texture)?,
            subsurface_texture: reader.optional(read_texture)?,
            anisotropy_texture: reader.optional(read_texture)?,
            height_texture: reader.optional(read_texture)?,
        };
        reader.finish()?;
        Ok(Self::new(descriptor)?)
    }
}

fn write_texture(bytes: &mut Vec<u8>, texture: &MaterialTexture) {
    let sampler = texture.sampler;
    bytes.extend_from_slice(&texture.image.to_bytes());
    bytes.extend_from_slice(&[
        u8::from(texture.uv_set == TextureUvSet::Uv1),
        u8::from(sampler.min_filter == FilterMode::Linear),
        u8::from(sampler.mag_filter == FilterMode::Linear),
        sampler.mipmap_filter.tag(),
        address_tag(sampler.address_mode_u),
        address_tag(sampler.address_mode_v),
        sampler.anisotropy_clamp.get(),
    ]);
    write_floats(bytes, texture.uv_transform.offset.to_array());
    write_floats(bytes, texture.uv_transform.scale.to_array());
    write_floats(bytes, [texture.uv_transform.rotation]);
}

fn read_texture(reader: &mut Reader<'_>) -> Result<MaterialTexture, CookedModelAssetError> {
    let image = reader.product()?;
    let [uv, min, mag, mip, u, v, anisotropy] = reader.array()?;
    let uv_set = match uv {
        0 => TextureUvSet::Uv0,
        1 => TextureUvSet::Uv1,
        _ => return Err(InvalidCooked("unknown texture UV set")),
    };
    Ok(MaterialTexture {
        image,
        uv_set,
        sampler: SamplerDescriptor {
            min_filter: read_filter(min)?,
            mag_filter: read_filter(mag)?,
            mipmap_filter: MipmapFilterMode::from_tag(mip)
                .ok_or(InvalidCooked("unknown mipmap filter"))?,
            address_mode_u: read_address(u)?,
            address_mode_v: read_address(v)?,
            anisotropy_clamp: AnisotropyClamp::new(anisotropy)
                .map_err(|_| InvalidCooked("invalid sampler anisotropy clamp"))?,
        },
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
