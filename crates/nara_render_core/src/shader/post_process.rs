use std::sync::Arc;

use naga::{Module, valid::ModuleInfo};
use nara_shader_build::post_process::{self, AbiError, ShaderInterface};

use crate::material::{MaterialParameterLayout, MaterialUniformField, shader::parameter_kind};

use super::{MAX_SHADER_SOURCE_BYTES, wgsl};

/// Immutable WGSL for one fullscreen post-process effect.
///
/// The shader declares `fs_main` with a `@builtin(position)` `vec4f` input and a
/// `@location(0)` `vec4f` result. The source texture, linear sampler and optional
/// parameter struct occupy bindings 0, 1 and 2 of group 0. The struct supports `f32`,
/// `i32`, `u32`, and two-, three-, or four-component `f32` vectors. Optional 3D scene inputs
/// occupy bindings 3 through 6 as documented by `CustomPostProcess`. Group 0 resources are
/// fragment-only. An optional `vs_main` takes the vertex index and returns the clip-space
/// position. The renderer supplies its stock fullscreen triangle when `vs_main` is absent.
#[derive(Clone, Debug)]
pub struct PostProcessShaderAsset(Arc<ShaderData>);

#[derive(Debug)]
struct ShaderData {
    wgsl: String,
    hash: blake3::Hash,
    interface: ShaderInterface<MaterialParameterLayout>,
}

impl PostProcessShaderAsset {
    /// Validates and stores a complete post-process WGSL module.
    pub fn from_wgsl(wgsl: impl Into<String>) -> Result<Self, PostProcessShaderError> {
        let wgsl = wgsl.into();
        let interface = inspect(&wgsl)?;
        let hash = blake3::hash(wgsl.as_bytes());
        Ok(Self(Arc::new(ShaderData {
            wgsl,
            hash,
            interface,
        })))
    }

    /// Lowers a code-first effect using the embedded `nara::` modules.
    #[cfg(feature = "shader-wesl")]
    pub fn from_wesl(source: super::WeslSource<'_>) -> Result<Self, PostProcessShaderError> {
        let wgsl = super::compile_post_process_wesl(source, |path, _| {
            Err(format!("no project module resolver for {path}"))
        })?;
        Self::from_wgsl(wgsl)
    }

    /// Reads the plain UTF-8 WGSL product emitted by Cook.
    pub fn from_cooked(bytes: &[u8]) -> Result<Self, PostProcessShaderError> {
        check_source_size(bytes.len())?;
        Self::from_wgsl(std::str::from_utf8(bytes)?)
    }

    #[must_use]
    pub fn wgsl(&self) -> &str {
        &self.0.wgsl
    }

    #[must_use]
    pub fn content_hash(&self) -> blake3::Hash {
        self.0.hash
    }

    #[must_use]
    pub fn has_custom_vertex(&self) -> bool {
        self.0.interface.custom_vertex
    }

    /// Reflected members and byte offsets for the optional group 0, binding 2 uniform.
    #[must_use]
    pub fn parameter_layout(&self) -> Option<&MaterialParameterLayout> {
        self.0.interface.parameters.as_ref()
    }

    #[cfg(feature = "wgpu")]
    pub(crate) fn scene_inputs(&self) -> post_process::PostProcessSceneInputs {
        self.0.interface.scene_inputs
    }
}

/// Loads post-process WGSL from an archive or a development import mount.
#[cfg(feature = "runtime")]
#[derive(Debug, Default, Clone, Copy)]
pub struct PostProcessShaderLoader;

#[cfg(feature = "runtime")]
impl nara_asset::AssetLoader for PostProcessShaderLoader {
    type Asset = PostProcessShaderAsset;
    type Error = PostProcessShaderError;

    fn cooked_kind(&self) -> Option<nara_asset::NpakEntryKind> {
        Some(nara_asset::NpakEntryKind::PostProcessShader)
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut nara_asset::AssetLoadContext<'_>,
    ) -> Result<Self::Asset, Self::Error> {
        if context.mode() != nara_asset::RuntimeAssetMode::Cooked {
            return Err(PostProcessShaderError::SourceUnsupported);
        }
        PostProcessShaderAsset::from_cooked(bytes)
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PostProcessShaderError {
    #[cfg(feature = "shader-wesl")]
    #[error(transparent)]
    Wesl(#[from] super::WeslError),
    #[error("post-process shader source exceeds the 1 MiB limit")]
    SourceLimit,
    #[error("post-process shader is not UTF-8")]
    Utf8(#[from] std::str::Utf8Error),
    #[error("post-process shader WGSL validation failed\n{0}")]
    Wgsl(String),
    #[error("invalid post-process shader ABI\n{0}")]
    Abi(String),
    #[error("load post-process shaders from a cooked archive or a project import mount")]
    SourceUnsupported,
}

/// Validates portable WGSL and the fullscreen post-process ABI used by the GPU pass.
pub fn validate_post_process_wgsl(source: &str) -> Result<(), PostProcessShaderError> {
    inspect(source).map(|_| ())
}

fn check_source_size(size: usize) -> Result<(), PostProcessShaderError> {
    if size > MAX_SHADER_SOURCE_BYTES {
        return Err(PostProcessShaderError::SourceLimit);
    }
    Ok(())
}

fn inspect(
    source: &str,
) -> Result<ShaderInterface<MaterialParameterLayout>, PostProcessShaderError> {
    check_source_size(source.len())?;
    let module = wgsl::parse_wgsl(source).map_err(PostProcessShaderError::Wgsl)?;
    let info = wgsl::validate_wgsl(&module, source).map_err(PostProcessShaderError::Wgsl)?;
    validate_abi(&module, &info)
        .map_err(|error| PostProcessShaderError::Abi(error.diagnostic(source, |_| None)))
}

pub(super) fn validate_abi(
    module: &Module,
    info: &ModuleInfo,
) -> Result<ShaderInterface<MaterialParameterLayout>, AbiError> {
    post_process::validate_abi(module, info, parameter_layout)
}

fn parameter_layout(
    module: &Module,
    members: &[naga::StructMember],
    size: u32,
) -> Result<MaterialParameterLayout, String> {
    let fields = members
        .iter()
        .enumerate()
        .map(|(index, member)| {
            let name = member.name.as_deref().unwrap_or_default();
            let kind = parameter_kind(&module.types[member.ty].inner)
                .filter(|_| member.binding.is_none())
                .ok_or_else(|| format!("unsupported parameter member '{name}' at @binding(2)"))?;
            // WGSL member names are independent of the semantic IDs on Rust declarations.
            MaterialUniformField::new(format!("field.{index}"), name, kind, member.offset)
                .map_err(|error| error.to_string())
        })
        .collect::<Result<_, _>>()?;
    MaterialParameterLayout::new(fields, size).map_err(|error| error.to_string())
}
