//! NPPS v1 stores a fixed header, UTF-8 WGSL, uniform members, and a BLAKE3 digest.
//! Multibyte integers use little-endian encoding. The digest covers all preceding bytes.

use crate::material::{
    MAX_MATERIAL_PARAMETERS, MaterialParameterKind, MaterialParameterLayout, MaterialUniformField,
};

#[cfg(any(test, feature = "shader-reflect"))]
use super::check_reflection_bounds;
use super::{
    MAX_SHADER_SOURCE_BYTES, PostProcessSceneInputs, PostProcessShaderError, ShaderInterface,
    check_source_size,
};

pub(super) const MAGIC: &[u8; 4] = b"NPPS";
const FORMAT_VERSION: u8 = 1;
const ABI_VERSION: u8 = 1;
const HEADER_BYTES: usize = 16;
const FIELD_HEADER_BYTES: usize = 9;
const MAX_BYTES: usize = HEADER_BYTES
    + 2 * MAX_SHADER_SOURCE_BYTES
    + MAX_MATERIAL_PARAMETERS * FIELD_HEADER_BYTES
    + blake3::OUT_LEN;
const CUSTOM_VERTEX: u8 = 1;
const SCENE_TEXTURES: [u8; 3] = [2, 4, 8];
const VIEW_UNIFORM: u8 = 16;
const USER_TEXTURES: [u8; 2] = [32, 64];
const KNOWN_FLAGS: u8 = 0x7f;
// The indices are wire tags, independent of the enum's declaration order.
const KINDS: [MaterialParameterKind; 6] = [
    MaterialParameterKind::F32,
    MaterialParameterKind::I32,
    MaterialParameterKind::U32,
    MaterialParameterKind::Vec2,
    MaterialParameterKind::Vec3,
    MaterialParameterKind::Vec4,
];

#[cfg(any(test, feature = "shader-reflect"))]
pub(super) fn encode(
    wgsl: &str,
    interface: &ShaderInterface,
) -> Result<Vec<u8>, PostProcessShaderError> {
    check_reflection_bounds(wgsl, interface)?;
    let fields = interface
        .parameters
        .as_ref()
        .map_or(&[][..], |layout| layout.fields());
    let size = interface
        .parameters
        .as_ref()
        .map_or(0, |layout| layout.byte_size());
    let mut flags = (CUSTOM_VERTEX * u8::from(interface.custom_vertex))
        | (VIEW_UNIFORM * u8::from(interface.scene_inputs.view_uniform));
    for (present, bit) in interface
        .scene_inputs
        .textures
        .into_iter()
        .zip(SCENE_TEXTURES)
    {
        flags |= bit * u8::from(present);
    }
    for (present, bit) in interface
        .scene_inputs
        .user_textures
        .into_iter()
        .zip(USER_TEXTURES)
    {
        flags |= bit * u8::from(present);
    }
    let mut bytes = Vec::with_capacity(HEADER_BYTES + wgsl.len() + blake3::OUT_LEN);
    bytes.extend_from_slice(MAGIC);
    bytes.extend_from_slice(&[FORMAT_VERSION, ABI_VERSION, flags, fields.len() as u8]);
    bytes.extend_from_slice(&(wgsl.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&size.to_le_bytes());
    bytes.extend_from_slice(wgsl.as_bytes());
    for field in fields {
        let tag = KINDS.iter().position(|&kind| kind == field.kind()).ok_or(
            PostProcessShaderError::Cooked("unsupported uniform member type"),
        )?;
        bytes.push(tag as u8);
        bytes.extend_from_slice(&field.offset().to_le_bytes());
        bytes.extend_from_slice(&(field.name().len() as u32).to_le_bytes());
        bytes.extend_from_slice(field.name().as_bytes());
    }
    let digest = blake3::hash(&bytes);
    bytes.extend_from_slice(digest.as_bytes());
    Ok(bytes)
}

pub(super) fn decode(bytes: &[u8]) -> Result<(&str, ShaderInterface), PostProcessShaderError> {
    use PostProcessShaderError::Cooked;

    if !bytes.starts_with(MAGIC) || bytes.len() > MAX_BYTES {
        return Err(Cooked("invalid envelope magic or size"));
    }
    let (body, digest) = bytes
        .split_last_chunk::<{ blake3::OUT_LEN }>()
        .ok_or(Cooked("missing content digest"))?;
    let (header, contents) = body
        .split_first_chunk::<HEADER_BYTES>()
        .ok_or(Cooked("truncated envelope header"))?;
    if header[4] != FORMAT_VERSION || header[5] != ABI_VERSION {
        return Err(Cooked("unsupported envelope or ABI version"));
    }
    let flags = header[6];
    if flags & !KNOWN_FLAGS != 0 {
        return Err(Cooked("unknown interface flags"));
    }
    let count = usize::from(header[7]);
    let source_len = u32::from_le_bytes(header[8..12].try_into().unwrap()) as usize;
    let uniform_size = u32::from_le_bytes(header[12..16].try_into().unwrap());
    check_source_size(source_len)?;
    if count > MAX_MATERIAL_PARAMETERS || (count == 0) != (uniform_size == 0) {
        return Err(Cooked("invalid uniform size or member count"));
    }
    let (wgsl, metadata) = contents
        .split_at_checked(source_len)
        .ok_or(Cooked("truncated WGSL source"))?;
    if metadata.len() > source_len + count * FIELD_HEADER_BYTES {
        return Err(Cooked("uniform members exceed envelope bounds"));
    }
    if blake3::hash(body).as_bytes() != digest {
        return Err(Cooked("content digest mismatch"));
    }
    let wgsl = std::str::from_utf8(wgsl)?;
    let parameters = decode_parameters(metadata, count, uniform_size)?;
    Ok((
        wgsl,
        ShaderInterface {
            custom_vertex: flags & CUSTOM_VERTEX != 0,
            scene_inputs: PostProcessSceneInputs {
                textures: SCENE_TEXTURES.map(|bit| flags & bit != 0),
                view_uniform: flags & VIEW_UNIFORM != 0,
                user_textures: USER_TEXTURES.map(|bit| flags & bit != 0),
            },
            parameters,
        },
    ))
}

fn decode_parameters(
    mut metadata: &[u8],
    count: usize,
    uniform_size: u32,
) -> Result<Option<MaterialParameterLayout>, PostProcessShaderError> {
    use PostProcessShaderError::Cooked;

    let mut fields = Vec::with_capacity(count);
    for index in 0..count {
        let (header, contents) = metadata
            .split_first_chunk::<FIELD_HEADER_BYTES>()
            .ok_or(Cooked("truncated uniform member"))?;
        let kind = *KINDS
            .get(usize::from(header[0]))
            .ok_or(Cooked("unknown uniform member type"))?;
        let offset = u32::from_le_bytes(header[1..5].try_into().unwrap());
        let name_len = u32::from_le_bytes(header[5..9].try_into().unwrap()) as usize;
        let (name, rest) = contents
            .split_at_checked(name_len)
            .ok_or(Cooked("truncated uniform member name"))?;
        fields.push(MaterialUniformField::new(
            format!("field.{index}"),
            std::str::from_utf8(name)?,
            kind,
            offset,
        )?);
        metadata = rest;
    }
    if !metadata.is_empty() {
        return Err(Cooked("unexpected trailing uniform data"));
    }
    if fields.is_empty() {
        Ok(None)
    } else {
        Ok(Some(MaterialParameterLayout::new(fields, uniform_size)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shader::PostProcessShaderAsset;

    const WGSL: &str = "
@group(0) @binding(0) var scene: texture_2d<f32>;
@group(0) @binding(1) var linear_sampler: sampler;
struct Params { scale: vec3f, alpha: f32 };
@group(0) @binding(2) var<uniform> params: Params;
@group(0) @binding(3) var depth: texture_depth_2d;
@fragment fn fs_main(@builtin(position) pos: vec4f) -> @location(0) vec4f {
    return vec4f(params.scale, params.alpha);
}
";

    fn product() -> Vec<u8> {
        let fields = vec![
            MaterialUniformField::new("field.0", "scale", MaterialParameterKind::Vec3, 0).unwrap(),
            MaterialUniformField::new("field.1", "alpha", MaterialParameterKind::F32, 12).unwrap(),
        ];
        let interface = ShaderInterface {
            custom_vertex: false,
            scene_inputs: PostProcessSceneInputs {
                textures: [true, false, false],
                view_uniform: false,
                user_textures: [false, false],
            },
            parameters: Some(MaterialParameterLayout::new(fields, 16).unwrap()),
        };
        encode(WGSL, &interface).unwrap()
    }

    fn update_digest(bytes: &mut [u8]) {
        let (body, digest) = bytes.split_last_chunk_mut::<{ blake3::OUT_LEN }>().unwrap();
        digest.copy_from_slice(blake3::hash(body).as_bytes());
    }

    #[test]
    fn cooked_half_preserves_device_admission_without_reflection() {
        use crate::{DeviceCapabilityLimits, PipelineRequirementViolation, PipelineRequirements};
        let source =
            format!("enable f16;\n{WGSL}").replace("params.alpha);", "f32(f16(params.alpha)));");
        let interface = PostProcessShaderAsset::from_cooked(&product()).unwrap();
        let bytes = encode(
            &source,
            &ShaderInterface {
                custom_vertex: false,
                scene_inputs: interface.scene_inputs(),
                parameters: interface.parameter_layout().cloned(),
            },
        )
        .unwrap();
        let asset = PostProcessShaderAsset::from_cooked(&bytes).unwrap();
        let requirements = PipelineRequirements::default().with_wgsl(asset.wgsl());
        let mut limits = DeviceCapabilityLimits::default();
        assert_eq!(
            requirements.check(&limits),
            Err(PipelineRequirementViolation::ShaderF16)
        );
        limits.shader_f16 = true;
        requirements.check(&limits).unwrap();
    }

    #[test]
    fn cooked_shader_preserves_source_uniform_layout_and_scene_inputs() {
        let bytes = product();
        let asset = PostProcessShaderAsset::from_cooked(&bytes).unwrap();
        assert_eq!(asset.wgsl(), WGSL);
        assert_eq!(asset.content_hash(), blake3::hash(WGSL.as_bytes()));
        assert!(!asset.has_custom_vertex());
        assert_eq!(asset.scene_inputs().textures, [true, false, false]);
        assert_eq!(asset.scene_inputs().textures().next().unwrap().binding(), 3);
        let layout = asset.parameter_layout().unwrap();
        assert_eq!(layout.fields()[1].offset(), 12);
        assert_eq!(layout.byte_size(), 16);
        #[cfg(feature = "shader-reflect")]
        assert_eq!(PostProcessShaderAsset::cook_wgsl(WGSL).unwrap(), bytes);
    }

    #[test]
    fn cooked_shader_rejects_invalid_headers_and_metadata() {
        let bytes = product();
        assert!(PostProcessShaderAsset::from_cooked(&bytes[..bytes.len() - 1]).is_err());
        let field = HEADER_BYTES + WGSL.len();
        for (index, value) in [
            (4, 2),
            (5, 2),
            (6, 128),
            (7, 255),
            (11, 255),
            (HEADER_BYTES, 255),
            (field, 255),
            (field + 1, 4),
            (field + 8, 255),
        ] {
            let mut damaged = bytes.clone();
            damaged[index] = value;
            update_digest(&mut damaged);
            assert!(
                PostProcessShaderAsset::from_cooked(&damaged).is_err(),
                "byte {index}"
            );
        }
    }

    #[cfg(feature = "shader-reflect")]
    #[test]
    fn reflection_rejects_metadata_that_differs_from_the_shader() {
        let mut bytes = product();
        bytes[6] ^= CUSTOM_VERTEX;
        update_digest(&mut bytes);
        assert!(matches!(
            PostProcessShaderAsset::from_cooked(&bytes),
            Err(PostProcessShaderError::Cooked(
                "reflection differs from WGSL"
            ))
        ));
        for bit in USER_TEXTURES {
            let mut mutated = product();
            mutated[6] ^= bit;
            update_digest(&mut mutated);
            assert!(matches!(
                PostProcessShaderAsset::from_cooked(&mutated),
                Err(PostProcessShaderError::Cooked(
                    "reflection differs from WGSL"
                ))
            ));
        }
    }

    #[test]
    fn cooked_v1_roundtrips_user_texture_flag_bits_5_and_6_and_rejects_bit_7() {
        for (slots, expected_bits) in [
            ([false, false], 0u8),
            ([true, false], 32u8),
            ([false, true], 64u8),
            ([true, true], 96u8),
        ] {
            let mut source = String::from(
                "@group(0) @binding(0) var scene: texture_2d<f32>;\n\
                 @group(0) @binding(1) var linear_sampler: sampler;\n",
            );
            if slots[0] {
                source.push_str("@group(0) @binding(7) var user_tex_0: texture_2d<f32>;\n");
            }
            if slots[1] {
                source.push_str("@group(0) @binding(8) var user_tex_1: texture_2d<f32>;\n");
            }
            source.push_str(
                "@fragment fn fs_main(@builtin(position) pos: vec4f) -> @location(0) vec4f {\n\
                     return textureLoad(scene, vec2i(pos.xy), 0);\n\
                 }\n",
            );
            let interface = ShaderInterface {
                custom_vertex: false,
                scene_inputs: PostProcessSceneInputs {
                    textures: [false; 3],
                    view_uniform: false,
                    user_textures: slots,
                },
                parameters: None,
            };
            let bytes = encode(&source, &interface).unwrap();
            assert_eq!(bytes[4], FORMAT_VERSION);
            assert_eq!(bytes[5], ABI_VERSION);
            assert_eq!(bytes[6], expected_bits);
            let decoded = PostProcessShaderAsset::from_cooked(&bytes).unwrap();
            assert_eq!(decoded.scene_inputs().user_textures, slots);
            #[cfg(feature = "shader-reflect")]
            assert_eq!(PostProcessShaderAsset::cook_wgsl(&source).unwrap(), bytes);

            let mut reserved = bytes.clone();
            reserved[6] |= 128;
            update_digest(&mut reserved);
            assert!(matches!(
                PostProcessShaderAsset::from_cooked(&reserved),
                Err(PostProcessShaderError::Cooked("unknown interface flags"))
            ));
        }
    }
}
