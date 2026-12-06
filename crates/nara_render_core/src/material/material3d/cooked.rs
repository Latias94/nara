use std::str;

use super::{
    CompiledMaterial3d, MATERIAL_3D_HOOK_ABI_VERSION, Material3dBinding, Material3dBindingKind,
    Material3dHooks, Material3dOptions, Material3dShaderError, MaterialLayoutTier,
    bindings::MAX_CUSTOM_BINDINGS, compile_material_3d,
};
use crate::material::{
    MAX_MATERIAL_PARAMETERS, MaterialDeclarationError, MaterialParameterKind,
    MaterialParameterLayout, MaterialUniformField,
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
const KNOWN_FLAGS: u8 = VERTEX | SURFACE | LIGHTING | SCENE_COLOR | GENERATED_PARAMETERS;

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

    /// Encodes NM3S v1 with little-endian scalars and a BLAKE3 digest over the whole record.
    pub fn encode_cooked(&self) -> Result<Vec<u8>, Material3dShaderAssetError> {
        let shader = self.compiled();
        validate_parameters(shader)?;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&MAGIC);
        bytes.extend_from_slice(&VERSION.to_le_bytes());
        bytes.extend_from_slice(&MATERIAL_3D_HOOK_ABI_VERSION.to_le_bytes());
        bytes.push(shader.options.tier as u8);
        let flags = if shader.hooks.vertex_displace {
            VERTEX
        } else {
            0
        } | if shader.hooks.surface_override {
            SURFACE
        } else {
            0
        } | if shader.hooks.lighting_custom {
            LIGHTING
        } else {
            0
        } | if shader.options.uses_scene_color {
            SCENE_COLOR
        } else {
            0
        } | if shader.generated_parameters {
            GENERATED_PARAMETERS
        } else {
            0
        };
        bytes.push(flags);
        bytes.extend_from_slice(&shader.options.vertex_bounds_padding.to_le_bytes());
        let source = shader.source.as_bytes();
        let source_len =
            u32::try_from(source.len()).map_err(|_| Material3dShaderAssetError::Limit)?;
        let authored_offset =
            u32::try_from(shader.authored_offset).map_err(|_| Material3dShaderAssetError::Limit)?;
        bytes.extend_from_slice(&source_len.to_le_bytes());
        bytes.extend_from_slice(&authored_offset.to_le_bytes());
        write_parameters(&mut bytes, shader.parameter_layout())?;
        let bindings = shader.resource_layout().bindings();
        bytes.push(bindings.len() as u8);
        for binding in bindings {
            write_binding(&mut bytes, *binding);
        }
        if bytes.len() + source.len() + DIGEST_BYTES > MAX_BYTES {
            return Err(Material3dShaderAssetError::Limit);
        }
        bytes.extend_from_slice(source);
        let digest = blake3::hash(&bytes);
        bytes.extend_from_slice(digest.as_bytes());
        Ok(bytes)
    }

    /// Decodes and verifies a cooked shader against the current material ABI and WGSL validator.
    pub fn from_cooked(bytes: &[u8]) -> Result<Self, Material3dShaderAssetError> {
        use Material3dShaderAssetError as Error;

        if bytes.len() > MAX_BYTES {
            return Err(Error::Limit);
        }
        let (body, digest) = bytes
            .split_last_chunk::<DIGEST_BYTES>()
            .ok_or(Error::Format)?;
        let mut input = Reader(body);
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
        if count > MAX_CUSTOM_BINDINGS {
            return Err(Error::Format);
        }
        let bindings = (0..count)
            .map(|_| read_binding(&mut input))
            .collect::<Result<Vec<_>, _>>()?;
        let source = str::from_utf8(input.take(source_len)?)?;
        if !input.0.is_empty() {
            return Err(Error::Format);
        }
        let authored = source.get(authored_offset..).ok_or(Error::Format)?;
        if !source.starts_with(options.tier.shader_base()) {
            return Err(Error::Metadata);
        }
        let compiled = compile_material_3d(authored, generated, options)?;
        validate_parameters(&compiled)?;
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
    #[error(
        "NM3S material_parameters must reflect into a bounded scalar/vector MaterialParameterLayout"
    )]
    UnsupportedParameters,
    #[error(transparent)]
    Shader(#[from] Material3dShaderError),
    #[error("load material shaders from a cooked archive or a project import mount")]
    SourceUnsupported,
}

fn validate_parameters(shader: &CompiledMaterial3d) -> Result<(), Material3dShaderAssetError> {
    if shader.parameter_layout().is_none()
        && shader
            .resource_layout()
            .bindings()
            .iter()
            .any(|binding| matches!(binding.kind, Material3dBindingKind::Uniform { .. }))
    {
        return Err(Material3dShaderAssetError::UnsupportedParameters);
    }
    Ok(())
}

/// Loads validated NM3S products in the asset runtime.
#[cfg(feature = "runtime")]
#[derive(Debug, Default, Clone, Copy)]
pub struct Material3dShaderLoader;

#[cfg(feature = "runtime")]
impl nara_asset::AssetLoader for Material3dShaderLoader {
    type Asset = Material3dShaderAsset;
    type Error = Material3dShaderAssetError;

    fn cooked_kind(&self) -> Option<nara_asset::NpakEntryKind> {
        Some(nara_asset::NpakEntryKind::Material3dShader)
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut nara_asset::AssetLoadContext<'_>,
    ) -> Result<Self::Asset, Self::Error> {
        if context.mode() != nara_asset::RuntimeAssetMode::Cooked {
            return Err(Material3dShaderAssetError::SourceUnsupported);
        }
        Material3dShaderAsset::from_cooked(bytes)
    }
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8], Material3dShaderAssetError> {
        let (bytes, rest) = self
            .0
            .split_at_checked(len)
            .ok_or(Material3dShaderAssetError::Format)?;
        self.0 = rest;
        Ok(bytes)
    }

    fn read<const N: usize>(&mut self) -> Result<[u8; N], Material3dShaderAssetError> {
        let (bytes, rest) = self
            .0
            .split_first_chunk()
            .ok_or(Material3dShaderAssetError::Format)?;
        self.0 = rest;
        Ok(*bytes)
    }

    fn byte(&mut self) -> Result<u8, Material3dShaderAssetError> {
        Ok(self.read::<1>()?[0])
    }

    fn text(&mut self) -> Result<&'a str, Material3dShaderAssetError> {
        let len = usize::from(u16::from_le_bytes(self.read()?));
        Ok(str::from_utf8(self.take(len)?)?)
    }
}

const PARAMETER_KINDS: [MaterialParameterKind; 6] = {
    use MaterialParameterKind::*;
    [F32, I32, U32, Vec2, Vec3, Vec4]
};

fn write_parameters(
    bytes: &mut Vec<u8>,
    layout: Option<&MaterialParameterLayout>,
) -> Result<(), Material3dShaderAssetError> {
    let Some(layout) = layout else {
        bytes.push(0);
        return Ok(());
    };
    bytes.push(layout.fields().len() as u8);
    bytes.extend_from_slice(&layout.byte_size().to_le_bytes());
    for field in layout.fields() {
        let tag = PARAMETER_KINDS
            .iter()
            .position(|&kind| kind == field.kind())
            .ok_or(Material3dShaderAssetError::Format)?;
        bytes.push(tag as u8);
        bytes.extend_from_slice(&field.offset().to_le_bytes());
        for text in [field.id(), field.name()] {
            let len = u16::try_from(text.len()).map_err(|_| Material3dShaderAssetError::Limit)?;
            bytes.extend_from_slice(&len.to_le_bytes());
            bytes.extend_from_slice(text.as_bytes());
        }
    }
    Ok(())
}

fn read_parameters(
    input: &mut Reader<'_>,
) -> Result<Option<MaterialParameterLayout>, Material3dShaderAssetError> {
    let count = usize::from(input.byte()?);
    if count == 0 {
        return Ok(None);
    }
    if count > MAX_MATERIAL_PARAMETERS {
        return Err(Material3dShaderAssetError::Format);
    }
    let span = u32::from_le_bytes(input.read()?);
    let mut fields = Vec::with_capacity(count);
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

fn write_binding(bytes: &mut Vec<u8>, binding: Material3dBinding) {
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
    bytes.extend_from_slice(&binding.binding.to_le_bytes());
    bytes.push(tag);
    bytes.extend_from_slice(&min_size.to_le_bytes());
}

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

#[cfg(test)]
mod tests;
