use std::str;

use nara_core::wire::{BoundedByteWriter, ByteReader, WireError};

use super::{
    CompiledMaterial3d, MATERIAL_3D_HOOK_ABI_VERSION, MAX_MATERIAL_3D_SOURCE_BYTES,
    Material3dBinding, Material3dBindingKind, Material3dHooks, Material3dOptions,
    Material3dResourceLayout, Material3dViewResources, MaterialLayoutTier, ShaderCompileError,
    bindings::MAX_CUSTOM_BINDINGS, material_digest,
};
use nara_render_frame::material::{
    MAX_MATERIAL_PARAMETERS, MaterialDeclarationError, MaterialParameterKind,
    MaterialParameterLayout, MaterialUniformField,
};

#[cfg(feature = "shader-reflect")]
use super::compile_material_3d;

const MAGIC: [u8; 4] = *b"NM3S";
const VERSION: u32 = 1;
const CLOUD: u8 = 1;
const WIND: u8 = 2;
const HISTORY: u8 = 4;
// The primary hook byte is full. The second flags byte travels in the same interface digest.
const SHADOW_RECEIVER: u8 = 8;
const MAX_BYTES: usize = 1024 * 1024;
const VERTEX: u8 = 1 << 0;
const SURFACE: u8 = 1 << 1;
const LIGHTING: u8 = 1 << 2;
const SCENE_COLOR: u8 = 1 << 3;
const GENERATED_PARAMETERS: u8 = 1 << 4;
const DIRECT_LIGHT: u8 = 1 << 5;
const INDIRECT_LIGHT: u8 = 1 << 6;
const SHADOW_COVERAGE: u8 = 1 << 7;

/// A compiled material shader product for headless Cook and runtime loading.
#[derive(Clone, Debug)]
pub struct Shader3dAsset(CompiledMaterial3d);

impl Shader3dAsset {
    #[must_use]
    pub fn reads_mesh_uv0(&self) -> bool {
        self.compiled().reads_mesh_uv0()
    }

    #[must_use]
    pub const fn from_compiled(compiled: CompiledMaterial3d) -> Self {
        Self(compiled)
    }

    #[must_use]
    pub const fn compiled(&self) -> &CompiledMaterial3d {
        &self.0
    }

    /// Encodes NM3S v1 with hook ABI v2, little-endian scalars, and a BLAKE3 digest.
    pub fn encode_cooked(&self) -> Result<Vec<u8>, Shader3dAssetError> {
        let shader = self.compiled();
        if shader.generated_parameters && shader.parameter_layout().is_none() {
            return Err(Shader3dAssetError::Format);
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
            (shader.hooks.shadow_coverage, SHADOW_COVERAGE),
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
        let base = shader.options.shader_base(shader.hooks);
        if !shader.source.is_char_boundary(shader.authored_offset)
            || shader.authored_offset >= shader.source.len()
        {
            return Err(Shader3dAssetError::Metadata);
        }
        let source = shader
            .source
            .strip_prefix(base.as_ref())
            .ok_or(Shader3dAssetError::Metadata)?
            .as_bytes();
        writer.put_len_u32(source.len()).map_err(map_wire_err)?;
        writer
            .put_len_u32(
                shader
                    .authored_offset
                    .checked_sub(base.len())
                    .ok_or(Shader3dAssetError::Metadata)?,
            )
            .map_err(map_wire_err)?;
        write_parameters(&mut writer, shader.parameter_layout())?;
        let bindings = shader.resource_layout().bindings();
        writer.put_len_u8(bindings.len()).map_err(map_wire_err)?;
        for binding in bindings {
            write_binding(&mut writer, *binding)?;
        }
        let view = shader.view_resources;
        let flags = (u8::from(view.cloud_shadow) * CLOUD)
            | (u8::from(view.wind_field) * WIND)
            | (u8::from(shader.previous_parameters_binding.is_some()) * HISTORY)
            | (u8::from(shader.hooks.shadow_receiver_offset) * SHADOW_RECEIVER);
        writer.put_u8(flags).map_err(map_wire_err)?;
        writer
            .put_bytes(blake3::hash(base.as_bytes()).as_bytes())
            .map_err(map_wire_err)?;
        let interface = blake3::hash(writer.as_slice());
        writer
            .put_bytes(interface.as_bytes())
            .map_err(map_wire_err)?;
        writer.put_bytes(&shader.digest).map_err(map_wire_err)?;
        writer.put_bytes(source).map_err(map_wire_err)?;
        let digest = blake3::hash(writer.as_slice());
        writer.put_bytes(digest.as_bytes()).map_err(map_wire_err)?;
        Ok(writer.into_bytes())
    }

    /// Checks the Cook interface, stock base and pipeline digest on all targets.
    /// Authoring builds additionally validate the assembled module with Naga.
    pub fn from_cooked(bytes: &[u8]) -> Result<Self, Shader3dAssetError> {
        use Shader3dAssetError as Error;

        if bytes.len() > MAX_BYTES {
            return Err(Error::Limit);
        }
        let (body, digest) = bytes
            .split_last_chunk::<{ blake3::OUT_LEN }>()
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
        let mut hooks = Material3dHooks {
            shadow_receiver_offset: false,
            vertex_displace: flags & VERTEX != 0,
            surface_override: flags & SURFACE != 0,
            shadow_coverage: flags & SHADOW_COVERAGE != 0,
            direct_light_custom: flags & DIRECT_LIGHT != 0,
            indirect_light_custom: flags & INDIRECT_LIGHT != 0,
            lighting_custom: flags & LIGHTING != 0,
        };
        let options = Material3dOptions {
            tier,
            uses_scene_color: flags & SCENE_COLOR != 0,
            vertex_bounds_padding: f32::from_le_bytes(input.read()?),
        }
        .canonical();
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
            .reserve_vec::<Material3dBinding>(count, MAX_CUSTOM_BINDINGS, 13)
            .map_err(|_| Error::Format)?;
        for _ in 0..count {
            bindings.push(read_binding(&mut input)?);
        }
        let view = input.byte()?;
        hooks.shadow_receiver_offset = view & SHADOW_RECEIVER != 0;
        let base = options.shader_base(hooks);
        if view & !(CLOUD | WIND | HISTORY | SHADOW_RECEIVER) != 0
            || hooks == Material3dHooks::default()
            || (tier == MaterialLayoutTier::UnlitCustom
                && (hooks.shadow_receiver_offset
                    || hooks.direct_light_custom
                    || hooks.indirect_light_custom))
            || input.read::<{ blake3::OUT_LEN }>()? != *blake3::hash(base.as_bytes()).as_bytes()
        {
            return Err(Error::Metadata);
        }
        if !options.vertex_bounds_padding.is_finite() || options.vertex_bounds_padding < 0.0 {
            return Err(ShaderCompileError::InvalidVertexBoundsPadding.into());
        }
        let metadata = &body[..body.len() - input.0.remaining()];
        let interface = input.read::<{ blake3::OUT_LEN }>()?;
        let digest = input.read::<{ blake3::OUT_LEN }>()?;
        let suffix = str::from_utf8(input.take(source_len)?)?;
        if !input.0.is_empty() {
            return Err(Error::Format);
        }
        let authored = suffix.get(authored_offset..).ok_or(Error::Format)?;
        if authored.is_empty()
            || authored_offset > MAX_MATERIAL_3D_SOURCE_BYTES
            || authored.len() > MAX_MATERIAL_3D_SOURCE_BYTES
        {
            return Err(Error::Limit);
        }
        let (resource_layout, cloud_slot_occupied) =
            Material3dResourceLayout::validate_abi(bindings, options, view & CLOUD != 0)?;
        if parameters
            .as_ref()
            .is_some_and(|p| Some(u64::from(p.byte_size())) != resource_layout.uniform_size())
            || (view & HISTORY != 0
                && (!hooks.vertex_displace || resource_layout.uniform_size().is_none()))
        {
            return Err(Error::Metadata);
        }
        let view_resources = Material3dViewResources {
            cloud_shadow: view & CLOUD != 0,
            wind_field: view & WIND != 0,
            cloud_slot_occupied,
        };
        let previous_parameters_binding =
            (view & HISTORY != 0).then(|| resource_layout.previous_slot());
        let source = [base.as_ref(), suffix].concat();
        #[cfg(feature = "shader-reflect")]
        {
            let checked = compile_material_3d(authored, generated, options)?;
            if checked.source != source
                || checked.authored_offset != base.len() + authored_offset
                || checked.hooks != hooks
                || checked.resource_layout != resource_layout
                || checked.parameter_layout != parameters
                || checked.view_resources != view_resources
                || checked.previous_parameters_binding != previous_parameters_binding
            {
                return Err(Error::Metadata);
            }
        }
        if interface != *blake3::hash(metadata).as_bytes()
            || digest != material_digest(&source, options, hooks)
        {
            return Err(Error::Metadata);
        }
        let compiled = CompiledMaterial3d {
            source,
            authored_offset: base.len() + authored_offset,
            digest,
            resource_layout,
            generated_parameters: generated.is_some(),
            parameter_layout: parameters,
            options,
            hooks,
            view_resources,
            previous_parameters_binding,
        };
        Ok(Self::from_compiled(compiled))
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Shader3dAssetError {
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

fn map_wire_err(error: WireError) -> Shader3dAssetError {
    match error {
        WireError::LimitExceeded { .. }
        | WireError::IntegerOverflow
        | WireError::AllocationFailed => Shader3dAssetError::Limit,
        WireError::InvalidUtf8(err) => Shader3dAssetError::Utf8(err),
        _ => Shader3dAssetError::Format,
    }
}

struct Reader<'a>(ByteReader<'a>);

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8], Shader3dAssetError> {
        self.0.take(len).map_err(|_| Shader3dAssetError::Format)
    }

    fn read<const N: usize>(&mut self) -> Result<[u8; N], Shader3dAssetError> {
        self.0.array().map_err(|_| Shader3dAssetError::Format)
    }

    fn byte(&mut self) -> Result<u8, Shader3dAssetError> {
        self.0.u8().map_err(|_| Shader3dAssetError::Format)
    }

    fn text(&mut self) -> Result<&'a str, Shader3dAssetError> {
        self.0.str_u16(usize::from(u16::MAX)).map_err(map_wire_err)
    }
}

const PARAMETER_KINDS: [MaterialParameterKind; 6] = {
    use MaterialParameterKind::*;
    [F32, I32, U32, Vec2, Vec3, Vec4]
};

// Each kind tag determines its WGSL alignment. MaterialParameterLayout checks
// field offsets, overlap and the final struct alignment against encase.
fn write_parameters(
    writer: &mut BoundedByteWriter,
    layout: Option<&MaterialParameterLayout>,
) -> Result<(), Shader3dAssetError> {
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
            .ok_or(Shader3dAssetError::Format)?;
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

fn read_parameters(
    input: &mut Reader<'_>,
) -> Result<Option<MaterialParameterLayout>, Shader3dAssetError> {
    let count = usize::from(input.byte()?);
    if count == 0 {
        return Ok(None);
    }
    let span = u32::from_le_bytes(input.read()?);
    let mut fields = input
        .0
        .reserve_vec::<MaterialUniformField>(count, MAX_MATERIAL_PARAMETERS, 9)
        .map_err(|_| Shader3dAssetError::Format)?;
    for _ in 0..count {
        let kind = *PARAMETER_KINDS
            .get(usize::from(input.byte()?))
            .ok_or(Shader3dAssetError::Format)?;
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
) -> Result<(), Shader3dAssetError> {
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

fn read_binding(input: &mut Reader<'_>) -> Result<Material3dBinding, Shader3dAssetError> {
    use Material3dBindingKind::*;

    let binding = u32::from_le_bytes(input.read()?);
    let tag = input.byte()?;
    let min_size = u64::from_le_bytes(input.read()?);
    let kind = match (tag, min_size) {
        (0, _) => Uniform { min_size },
        (1, _) => Storage { min_size },
        (2, 0) => SceneColorImage,
        (3, 0) => SceneColorSampler,
        (4, 0) => Texture2d,
        (5, 0) => Texture2dArray,
        (6, 0) => Sampler,
        _ => return Err(Shader3dAssetError::Format),
    };
    Ok(Material3dBinding { binding, kind })
}

#[cfg(all(test, feature = "shader-reflect"))]
#[path = "../../tests/unit/material3d/cooked.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/unit/material3d/shipping.rs"]
mod shipping;
