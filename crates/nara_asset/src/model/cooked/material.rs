use nara_core::{Color, Vec3};

use crate::{
    image::{AddressMode, FilterMode, SamplerDescriptor},
    model::{
        Material3dAsset, Material3dDescriptor, MaterialAlphaMode, MaterialTexture, TextureUvSet,
    },
};

use super::{CookedModelAssetError, InvalidCooked, Reader, header, write_floats};

const MAGIC: &[u8] = b"NMAT3";

impl Material3dAsset {
    /// Encodes NMAT3 v1. After the magic and little-endian `u16` version, the factors are
    /// little-endian `f32` in descriptor order (linear base RGBA, metallic, roughness,
    /// linear emissive RGB, normal scale, and occlusion strength). The next bytes are the
    /// alpha tag (0 opaque, 1 mask followed by a cutoff `f32`, 2 blend), the double-sided
    /// boolean, and five texture options in descriptor order. Each texture uses a 0/1
    /// presence byte and, when present, a 32-byte product, UV tag (0 or 1), three filter
    /// tags (min, mag, mip), and two address tags (U, V). Filters are 0 nearest or 1 linear.
    /// Address modes are 0 clamp, 1 repeat, and 2 mirror repeat.
    pub fn encode_cooked(&self) -> Result<Vec<u8>, CookedModelAssetError> {
        let descriptor = self.descriptor();
        let Color { r, g, b, a } = descriptor.base_color;
        let mut bytes = header(MAGIC);
        write_floats(
            &mut bytes,
            [r, g, b, a, descriptor.metallic, descriptor.roughness],
        );
        write_floats(&mut bytes, descriptor.emissive.to_array());
        write_floats(
            &mut bytes,
            [descriptor.normal_scale, descriptor.occlusion_strength],
        );
        match descriptor.alpha_mode {
            MaterialAlphaMode::Opaque => bytes.push(0),
            MaterialAlphaMode::Mask { cutoff } => {
                bytes.push(1);
                write_floats(&mut bytes, [cutoff]);
            }
            MaterialAlphaMode::Blend => bytes.push(2),
        }
        bytes.push(u8::from(descriptor.double_sided));
        for texture in descriptor.textures() {
            bytes.push(u8::from(texture.is_some()));
            if let Some(texture) = texture {
                write_texture(&mut bytes, texture);
            }
        }
        Ok(bytes)
    }

    /// Decodes one NMAT3 v1 material and validates its factors and texture references.
    pub fn from_cooked(bytes: &[u8]) -> Result<Self, CookedModelAssetError> {
        let mut reader = Reader::open(bytes, MAGIC)?;
        let [r, g, b, a, metallic, roughness] = reader.floats()?;
        let emissive = Vec3::from_array(reader.floats()?);
        let [normal_scale, occlusion_strength] = reader.floats()?;
        let alpha_mode = match reader.array()? {
            [0] => MaterialAlphaMode::Opaque,
            [1] => MaterialAlphaMode::Mask {
                cutoff: f32::from_le_bytes(reader.array()?),
            },
            [2] => MaterialAlphaMode::Blend,
            _ => return Err(InvalidCooked("unknown alpha mode")),
        };
        let descriptor = Material3dDescriptor {
            base_color: Color::rgba(r, g, b, a),
            metallic,
            roughness,
            emissive,
            normal_scale,
            occlusion_strength,
            alpha_mode,
            double_sided: reader.boolean()?,
            base_color_texture: reader.optional(read_texture)?,
            metallic_roughness_texture: reader.optional(read_texture)?,
            normal_texture: reader.optional(read_texture)?,
            occlusion_texture: reader.optional(read_texture)?,
            emissive_texture: reader.optional(read_texture)?,
        };
        reader.finish()?;
        Ok(Self::new(descriptor)?)
    }
}

fn write_texture(bytes: &mut Vec<u8>, texture: MaterialTexture) {
    let sampler = texture.sampler;
    bytes.extend_from_slice(&texture.image.to_bytes());
    bytes.extend_from_slice(&[
        u8::from(texture.uv_set == TextureUvSet::Uv1),
        u8::from(sampler.min_filter == FilterMode::Linear),
        u8::from(sampler.mag_filter == FilterMode::Linear),
        u8::from(sampler.mipmap_filter == FilterMode::Linear),
        address_tag(sampler.address_mode_u),
        address_tag(sampler.address_mode_v),
    ]);
}

fn read_texture(reader: &mut Reader<'_>) -> Result<MaterialTexture, CookedModelAssetError> {
    let image = reader.product()?;
    let [uv, min, mag, mip, u, v] = reader.array()?;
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
            mipmap_filter: read_filter(mip)?,
            address_mode_u: read_address(u)?,
            address_mode_v: read_address(v)?,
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
