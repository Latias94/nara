use std::str;

#[cfg(feature = "shader-reflect")]
use nara_core::wire::ByteReader;
use nara_core::wire::{BoundedByteWriter, WireError};

use super::{
    CompiledMaterial3d, MATERIAL_3D_HOOK_ABI_VERSION, Material3dBinding, Material3dBindingKind,
    ShaderCompileError,
};
#[cfg(feature = "shader-reflect")]
use super::{
    Material3dHooks, Material3dOptions, MaterialLayoutTier, bindings::MAX_CUSTOM_BINDINGS,
    compile_material_3d,
};
use nara_render_frame::material::{
    MaterialDeclarationError, MaterialParameterKind, MaterialParameterLayout,
};
#[cfg(feature = "shader-reflect")]
use nara_render_frame::material::{
    MAX_MATERIAL_PARAMETERS, MaterialUniformField,
};

const MAGIC: [u8; 4] = *b"NM3S";
const VERSION: u32 = 1;
const MAX_BYTES: usize = 1024 * 1024;
const DIGEST_BYTES: usize = 32;
const VERTEX: u8 = 1 << 0;
const SURFACE: u8 = 1 << 1;
const LIGHTING: u8 = 1 << 2;
const SCENE_COLOR: u8 = 1 << 3;
const GENERATED_PARAMETERS: u8 = 1 << 4;
const DIRECT_LIGHT: u8 = 1 << 5;
const INDIRECT_LIGHT: u8 = 1 << 6;
#[cfg(feature = "shader-reflect")]
const KNOWN_FLAGS: u8 = VERTEX
    | SURFACE
    | LIGHTING
    | SCENE_COLOR
    | GENERATED_PARAMETERS
    | DIRECT_LIGHT
    | INDIRECT_LIGHT;

/// A compiled material shader product for headless Cook and runtime loading.
#[derive(Clone, Debug)]
pub struct Material3dShaderAsset(CompiledMaterial3d);

impl Material3dShaderAsset {
    #[must_use]
    pub const fn from_compiled(compiled: CompiledMaterial3d) -> Self {
        Self(compiled)
    }

    #[must_use]
    pub const fn compiled(&self) -> &CompiledMaterial3d {
        &self.0
    }

    /// Encodes NM3S v1 with hook ABI v1, little-endian scalars, and a BLAKE3 digest.
    pub fn encode_cooked(&self) -> Result<Vec<u8>, Material3dShaderAssetError> {
        let shader = self.compiled();
        if shader.generated_parameters && shader.parameter_layout().is_none() {
            return Err(Material3dShaderAssetError::Format);
        }
        let mut writer = BoundedByteWriter::new(MAX_BYTES);
        writer.put_bytes(&MAGIC).map_err(map_wire_err)?;
        writer.put_u32(VERSION).map_err(map_wire_err)?;
        writer
            .put_u32(MATERIAL_3D_HOOK_ABI_VERSION)
            .map_err(map_wire_err)?;
        writer
            .put_u8(shader.options.tier as u8)
            .map_err(map_wire_err)?;
        let flags = [
            (shader.hooks.vertex_displace, VERTEX),
            (shader.hooks.surface_override, SURFACE),
            (shader.hooks.lighting_custom, LIGHTING),
            (shader.options.uses_scene_color, SCENE_COLOR),
            (shader.generated_parameters, GENERATED_PARAMETERS),
            (shader.hooks.direct_light_custom, DIRECT_LIGHT),
            (shader.hooks.indirect_light_custom, INDIRECT_LIGHT),
        ]
        .into_iter()
        .fold(0, |flags, (present, bit)| {
            flags | if present { bit } else { 0 }
        });
        writer.put_u8(flags).map_err(map_wire_err)?;
        writer
            .put_f32(shader.options.vertex_bounds_padding)
            .map_err(map_wire_err)?;
        let source = shader.source.as_bytes();
        writer.put_len_u32(source.len()).map_err(map_wire_err)?;
        writer
            .put_len_u32(shader.authored_offset)
            .map_err(map_wire_err)?;
        write_parameters(&mut writer, shader.parameter_layout())?;
        let bindings = shader.resource_layout().bindings();
        writer.put_len_u8(bindings.len()).map_err(map_wire_err)?;
        for binding in bindings {
            write_binding(&mut writer, *binding)?;
        }
        writer
            .check_additional(source.len() + DIGEST_BYTES)
            .map_err(map_wire_err)?;
        writer.put_bytes(source).map_err(map_wire_err)?;
        let digest = blake3::hash(writer.as_slice());
        writer.put_bytes(digest.as_bytes()).map_err(map_wire_err)?;
        Ok(writer.into_bytes())
    }

    /// Decodes NM3S v1 and verifies the shader against hook ABI v1 and the WGSL validator.
    #[cfg(feature = "shader-reflect")]
    pub fn from_cooked(bytes: &[u8]) -> Result<Self, Material3dShaderAssetError> {
        use Material3dShaderAssetError as Error;

        if bytes.len() > MAX_BYTES {
            return Err(Error::Limit);
        }
        let (body, digest) = bytes
            .split_last_chunk::<DIGEST_BYTES>()
            .ok_or(Error::Format)?;
        let mut input = Reader(ByteReader::new(body));
        if input.read::<4>()? != MAGIC {
            return Err(Error::Format);
        }
        let version = u32::from_le_bytes(input.read()?);
        if version != VERSION {
            return Err(Error::Version(version));
        }
        let abi = u32::from_le_bytes(input.read()?);
        if abi != MATERIAL_3D_HOOK_ABI_VERSION {
            return Err(Error::HookAbi(abi));
        }
        if blake3::hash(body).as_bytes() != digest {
            return Err(Error::Digest);
        }
        let tier = match input.byte()? {
            0 => MaterialLayoutTier::FullPbr,
            1 => MaterialLayoutTier::LeanPbr,
            2 => MaterialLayoutTier::UnlitCustom,
            _ => return Err(Error::Format),
        };
        let flags = input.byte()?;
        if flags & !KNOWN_FLAGS != 0 {
            return Err(Error::Format);
        }
        let hooks = Material3dHooks {
            vertex_displace: flags & VERTEX != 0,
            surface_override: flags & SURFACE != 0,
            direct_light_custom: flags & DIRECT_LIGHT != 0,
            indirect_light_custom: flags & INDIRECT_LIGHT != 0,
            lighting_custom: flags & LIGHTING != 0,
        };
        let options = Material3dOptions {
            tier,
            uses_scene_color: flags & SCENE_COLOR != 0,
            vertex_bounds_padding: f32::from_le_bytes(input.read()?),
        };
        let source_len = u32::from_le_bytes(input.read()?) as usize;
        let authored_offset = u32::from_le_bytes(input.read()?) as usize;
        let parameters = read_parameters(&mut input)?;
        let generated = if flags & GENERATED_PARAMETERS == 0 {
            None
        } else {
            Some(parameters.as_ref().ok_or(Error::Format)?)
        };
        let count = usize::from(input.byte()?);
        let mut bindings = input
            .0
            .reserve_vec::<Material3dBinding>(count, MAX_CUSTOM_BINDINGS, 5)
            .map_err(|_| Error::Format)?;
        for _ in 0..count {
            bindings.push(read_binding(&mut input)?);
        }
        let source = str::from_utf8(input.take(source_len)?)?;
        if !input.0.is_empty() {
            return Err(Error::Format);
        }
        let authored = source.get(authored_offset..).ok_or(Error::Format)?;
        if !source.starts_with(options.shader_base()) {
            return Err(Error::Metadata);
        }
        let compiled = compile_material_3d(authored, generated, options)?;
        if compiled.source() != source
            || compiled.authored_offset != authored_offset
            || compiled.hooks() != hooks
            || compiled.resource_layout().bindings() != bindings.as_slice()
            || compiled.parameter_layout() != parameters.as_ref()
        {
            return Err(Error::Metadata);
        }
        Ok(Self::from_compiled(compiled))
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Material3dShaderAssetError {
    #[error("invalid NM3S record")]
    Format,
    #[error("unsupported NM3S version {0}")]
    Version(u32),
    #[error("unsupported material hook ABI {0}")]
    HookAbi(u32),
    #[error("NM3S exceeds the cooked shader size limit")]
    Limit,
    #[error("NM3S BLAKE3 digest mismatch")]
    Digest,
    #[error("NM3S assembly or reflected metadata does not match the validated shader")]
    Metadata,
    #[error("NM3S contains invalid UTF-8")]
    Utf8(#[from] str::Utf8Error),
    #[error("invalid NM3S parameter layout: {0}")]
    Parameters(#[from] MaterialDeclarationError),
    #[error(transparent)]
    Shader(#[from] ShaderCompileError),
    #[error("load material shaders from a cooked archive or a project import mount")]
    SourceUnsupported,
}

fn map_wire_err(error: WireError) -> Material3dShaderAssetError {
    match error {
        WireError::LimitExceeded { .. }
        | WireError::IntegerOverflow
        | WireError::AllocationFailed => Material3dShaderAssetError::Limit,
        WireError::InvalidUtf8(err) => Material3dShaderAssetError::Utf8(err),
        _ => Material3dShaderAssetError::Format,
    }
}

#[cfg(feature = "shader-reflect")]
struct Reader<'a>(ByteReader<'a>);

#[cfg(feature = "shader-reflect")]
impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8], Material3dShaderAssetError> {
        self.0
            .take(len)
            .map_err(|_| Material3dShaderAssetError::Format)
    }

    fn read<const N: usize>(&mut self) -> Result<[u8; N], Material3dShaderAssetError> {
        self.0
            .array()
            .map_err(|_| Material3dShaderAssetError::Format)
    }

    fn byte(&mut self) -> Result<u8, Material3dShaderAssetError> {
        self.0.u8().map_err(|_| Material3dShaderAssetError::Format)
    }

    fn text(&mut self) -> Result<&'a str, Material3dShaderAssetError> {
        self.0.str_u16(usize::from(u16::MAX)).map_err(map_wire_err)
    }
}

const PARAMETER_KINDS: [MaterialParameterKind; 6] = {
    use MaterialParameterKind::*;
    [F32, I32, U32, Vec2, Vec3, Vec4]
};

fn write_parameters(
    writer: &mut BoundedByteWriter,
    layout: Option<&MaterialParameterLayout>,
) -> Result<(), Material3dShaderAssetError> {
    let Some(layout) = layout else {
        writer.put_u8(0).map_err(map_wire_err)?;
        return Ok(());
    };
    writer
        .put_len_u8(layout.fields().len())
        .map_err(map_wire_err)?;
    writer.put_u32(layout.byte_size()).map_err(map_wire_err)?;
    for field in layout.fields() {
        let tag = PARAMETER_KINDS
            .iter()
            .position(|&kind| kind == field.kind())
            .ok_or(Material3dShaderAssetError::Format)?;
        writer.put_len_u8(tag).map_err(map_wire_err)?;
        writer.put_u32(field.offset()).map_err(map_wire_err)?;
        for text in [field.id(), field.name()] {
            writer
                .put_str_u16(text, usize::from(u16::MAX))
                .map_err(map_wire_err)?;
        }
    }
    Ok(())
}

#[cfg(feature = "shader-reflect")]
fn read_parameters(
    input: &mut Reader<'_>,
) -> Result<Option<MaterialParameterLayout>, Material3dShaderAssetError> {
    let count = usize::from(input.byte()?);
    if count == 0 {
        return Ok(None);
    }
    let span = u32::from_le_bytes(input.read()?);
    let mut fields = input
        .0
        .reserve_vec::<MaterialUniformField>(count, MAX_MATERIAL_PARAMETERS, 9)
        .map_err(|_| Material3dShaderAssetError::Format)?;
    for _ in 0..count {
        let kind = *PARAMETER_KINDS
            .get(usize::from(input.byte()?))
            .ok_or(Material3dShaderAssetError::Format)?;
        let offset = u32::from_le_bytes(input.read()?);
        fields.push(MaterialUniformField::new(
            input.text()?,
            input.text()?,
            kind,
            offset,
        )?);
    }
    Ok(Some(MaterialParameterLayout::new(fields, span)?))
}

fn write_binding(
    writer: &mut BoundedByteWriter,
    binding: Material3dBinding,
) -> Result<(), Material3dShaderAssetError> {
    use Material3dBindingKind::*;

    let (tag, min_size) = match binding.kind {
        Uniform { min_size } => (0, min_size),
        Storage { min_size } => (1, min_size),
        SceneColorImage => (2, 0),
        SceneColorSampler => (3, 0),
        Texture2d => (4, 0),
        Texture2dArray => (5, 0),
        Sampler => (6, 0),
    };
    writer.put_u32(binding.binding).map_err(map_wire_err)?;
    writer.put_u8(tag).map_err(map_wire_err)?;
    writer.put_u64(min_size).map_err(map_wire_err)
}

#[cfg(feature = "shader-reflect")]
fn read_binding(input: &mut Reader<'_>) -> Result<Material3dBinding, Material3dShaderAssetError> {
    use Material3dBindingKind::*;

    let binding = u32::from_le_bytes(input.read()?);
    let tag = input.byte()?;
    let min_size = u64::from_le_bytes(input.read()?);
    let kind = match (tag, min_size) {
        (0, 1..) => Uniform { min_size },
        (1, 1..) => Storage { min_size },
        (2, 0) => SceneColorImage,
        (3, 0) => SceneColorSampler,
        (4, 0) => Texture2d,
        (5, 0) => Texture2dArray,
        (6, 0) => Sampler,
        _ => return Err(Material3dShaderAssetError::Format),
    };
    Ok(Material3dBinding { binding, kind })
}

#[cfg(all(test, feature = "shader-reflect"))]
#[path = "../../tests/unit/material3d/cooked.rs"]
mod tests;
