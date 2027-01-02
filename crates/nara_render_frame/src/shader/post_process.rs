mod cooked;

use std::sync::Arc;

#[cfg(feature = "shader-reflect")]
use naga::{Module, valid::ModuleInfo};
#[cfg(feature = "shader-reflect")]
use nara_shader_build::post_process::{self, AbiError};

use crate::material::{MaterialDeclarationError, MaterialParameterLayout};
#[cfg(feature = "shader-reflect")]
use crate::material::{MaterialUniformField, shader::parameter_kind};

use super::MAX_SHADER_SOURCE_BYTES;
#[cfg(feature = "shader-reflect")]
use super::wgsl;

/// Group 0 binding of the optional per-view uniform.
pub const POST_VIEW_BINDING: u32 = 6;
/// Byte size of the optional per-view uniform.
pub const POST_VIEW_SIZE: u32 = 128;

#[cfg(feature = "shader-reflect")]
const _: () = {
    assert!(POST_VIEW_BINDING == post_process::POST_VIEW_BINDING);
    assert!(POST_VIEW_SIZE == post_process::POST_VIEW_SIZE);
    assert!(
        PostProcessSceneTexture::Depth.binding()
            == post_process::PostProcessSceneTexture::Depth.binding()
    );
    assert!(
        PostProcessSceneTexture::Normals.binding()
            == post_process::PostProcessSceneTexture::Normals.binding()
    );
    assert!(
        PostProcessSceneTexture::Velocity.binding()
            == post_process::PostProcessSceneTexture::Velocity.binding()
    );
    assert!(
        PostProcessSceneInputs::USER_TEXTURE_BINDINGS[0]
            == post_process::POST_USER_TEXTURE_BINDINGS[0]
    );
    assert!(
        PostProcessSceneInputs::USER_TEXTURE_BINDINGS[1]
            == post_process::POST_USER_TEXTURE_BINDINGS[1]
    );
};

/// Scene texture available to a fullscreen post-process shader.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PostProcessSceneTexture {
    Depth = 0,
    Normals = 1,
    Velocity = 2,
}

impl PostProcessSceneTexture {
    pub const ALL: [Self; 3] = [Self::Depth, Self::Normals, Self::Velocity];

    pub const fn binding(self) -> u32 {
        3 + self as u32
    }
}

/// Optional group 0 resources declared by a fullscreen post-process shader.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PostProcessSceneInputs {
    pub textures: [bool; 3],
    pub view_uniform: bool,
    pub user_textures: [bool; 2],
}

impl PostProcessSceneInputs {
    /// Group 0 bindings for optional user-supplied `texture_2d<f32>` slots (`@binding(7..=8)`).
    pub const USER_TEXTURE_BINDINGS: [u32; 2] = [7, 8];

    pub fn textures(self) -> impl Iterator<Item = PostProcessSceneTexture> {
        PostProcessSceneTexture::ALL
            .into_iter()
            .filter(move |texture| self.textures[*texture as usize])
    }

    pub fn user_texture_slots(self) -> impl Iterator<Item = (usize, u32)> {
        Self::USER_TEXTURE_BINDINGS
            .into_iter()
            .enumerate()
            .filter(move |&(slot, _)| self.user_textures[slot])
    }
}

/// Immutable WGSL for one fullscreen post-process effect.
///
/// The shader declares `fs_main` with a `@builtin(position)` `vec4f` input and a
/// `@location(0)` `vec4f` result. The source texture, linear sampler and optional
/// parameter struct occupy bindings 0, 1 and 2 of group 0. The struct supports `f32`,
/// `i32`, `u32`, and two-, three-, or four-component `f32` vectors. Optional 3D scene inputs
/// occupy bindings 3 through 5, the optional view uniform occupies binding 6, and optional
/// user-supplied filterable `texture_2d<f32>` slots occupy bindings 7 and 8 (available on
/// both 2D and 3D cameras and sampled via binding 1). Group 0 resources are fragment-only.
/// An optional `vs_main` takes the vertex index and returns the clip-space position.
/// The renderer supplies its stock fullscreen triangle when `vs_main` is absent.
#[derive(Clone, Debug)]
pub struct PostProcessShaderAsset(Arc<ShaderData>);

#[derive(Debug)]
struct ShaderData {
    wgsl: String,
    hash: blake3::Hash,
    interface: ShaderInterface,
}

#[derive(Debug, PartialEq, Eq)]
struct ShaderInterface {
    custom_vertex: bool,
    scene_inputs: PostProcessSceneInputs,
    parameters: Option<MaterialParameterLayout>,
}

impl PostProcessShaderAsset {
    /// Validates and stores a complete post-process WGSL module.
    #[cfg(feature = "shader-reflect")]
    pub fn from_wgsl(wgsl: impl Into<String>) -> Result<Self, PostProcessShaderError> {
        let wgsl = wgsl.into();
        let interface = inspect(&wgsl)?;
        Ok(Self::new(wgsl, interface))
    }

    fn new(wgsl: String, interface: ShaderInterface) -> Self {
        let hash = blake3::hash(wgsl.as_bytes());
        Self(Arc::new(ShaderData {
            wgsl,
            hash,
            interface,
        }))
    }

    /// Uses reflection produced by a trusted shader build for this exact WGSL module.
    /// Checks the source and uniform bounds before storing the asset.
    #[doc(hidden)]
    pub fn from_prereflected(
        wgsl: &str,
        custom_vertex: bool,
        scene_inputs: PostProcessSceneInputs,
        parameters: Option<MaterialParameterLayout>,
    ) -> Result<Self, PostProcessShaderError> {
        Self::from_interface(
            wgsl,
            ShaderInterface {
                custom_vertex,
                scene_inputs,
                parameters,
            },
        )
    }

    fn from_interface(
        wgsl: &str,
        interface: ShaderInterface,
    ) -> Result<Self, PostProcessShaderError> {
        check_reflection_bounds(wgsl, &interface)?;
        Ok(Self::new(wgsl.to_owned(), interface))
    }

    /// Validates source and encodes the reflected interface for delivery.
    #[cfg(feature = "shader-reflect")]
    pub fn cook_wgsl(wgsl: &str) -> Result<Vec<u8>, PostProcessShaderError> {
        let interface = inspect(wgsl)?;
        cooked::encode(wgsl, &interface)
    }

    /// Lowers a code-first effect using the embedded `nara::` modules.
    #[cfg(feature = "shader-wesl")]
    pub fn from_wesl(source: super::WeslSource<'_>) -> Result<Self, PostProcessShaderError> {
        let wgsl = super::compile_post_process_wesl(source, |path, _| {
            Err(format!("no project module resolver for {path}"))
        })?;
        Self::from_wgsl(wgsl)
    }

    /// Reads a shader product from a trusted cooked archive or build.
    /// With `shader-reflect`, also validates the WGSL and checks the metadata against it.
    /// Development import mounts can supply plain UTF-8 WGSL with `shader-reflect`.
    pub fn from_cooked(bytes: &[u8]) -> Result<Self, PostProcessShaderError> {
        #[cfg(feature = "shader-reflect")]
        if !bytes.starts_with(cooked::MAGIC) {
            check_source_size(bytes.len())?;
            return Self::from_wgsl(std::str::from_utf8(bytes)?);
        }
        let (wgsl, interface) = cooked::decode(bytes)?;
        let asset = Self::from_interface(wgsl, interface)?;
        #[cfg(feature = "shader-reflect")]
        if inspect(wgsl)? != asset.0.interface {
            return Err(PostProcessShaderError::Cooked(
                "reflection differs from WGSL",
            ));
        }
        Ok(asset)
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

    #[must_use]
    pub fn scene_inputs(&self) -> PostProcessSceneInputs {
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

    fn cooked_kind(&self) -> Option<nara_asset_core::NpakEntryKind> {
        Some(nara_asset_core::NpakEntryKind::PostProcessShader)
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
    #[error("invalid cooked post-process shader: {0}")]
    Cooked(&'static str),
    #[error("invalid cooked post-process uniform layout")]
    Layout(#[from] MaterialDeclarationError),
    #[error("load post-process shaders from a cooked archive or a project import mount")]
    SourceUnsupported,
}

/// Validates portable WGSL and the fullscreen post-process ABI used by the GPU pass.
#[cfg(feature = "shader-reflect")]
pub fn validate_post_process_wgsl(source: &str) -> Result<(), PostProcessShaderError> {
    inspect(source).map(|_| ())
}

fn check_source_size(size: usize) -> Result<(), PostProcessShaderError> {
    if size > MAX_SHADER_SOURCE_BYTES {
        return Err(PostProcessShaderError::SourceLimit);
    }
    Ok(())
}

fn check_reflection_bounds(
    source: &str,
    interface: &ShaderInterface,
) -> Result<(), PostProcessShaderError> {
    check_source_size(source.len())?;
    if source.trim().is_empty() {
        return Err(PostProcessShaderError::Cooked("empty WGSL source"));
    }
    if let Some(layout) = &interface.parameters {
        let fields = layout.fields();
        if fields[0].offset() != 0
            || fields
                .windows(2)
                .any(|pair| pair[0].offset() >= pair[1].offset())
            || fields.iter().map(|field| field.name().len()).sum::<usize>() > source.len()
            || fields.iter().any(|field| {
                field
                    .name()
                    .chars()
                    .any(|c| c.is_whitespace() || c.is_control())
            })
        {
            return Err(PostProcessShaderError::Cooked(
                "invalid uniform member names or offsets",
            ));
        }
    }
    Ok(())
}

#[cfg(feature = "shader-reflect")]
fn inspect(source: &str) -> Result<ShaderInterface, PostProcessShaderError> {
    check_source_size(source.len())?;
    let module = wgsl::parse_wgsl(source).map_err(PostProcessShaderError::Wgsl)?;
    let info =
        wgsl::validate_authored(&module, source, |_| None).map_err(PostProcessShaderError::Wgsl)?;
    let interface = validate_abi(&module, &info)
        .map_err(|error| PostProcessShaderError::Abi(error.diagnostic(source, |_| None)))?;
    Ok(ShaderInterface {
        custom_vertex: interface.custom_vertex,
        scene_inputs: PostProcessSceneInputs {
            textures: interface.scene_inputs.textures,
            view_uniform: interface.scene_inputs.view_uniform,
            user_textures: interface.scene_inputs.user_textures,
        },
        parameters: interface.parameters,
    })
}

#[cfg(feature = "shader-reflect")]
pub(super) fn validate_abi(
    module: &Module,
    info: &ModuleInfo,
) -> Result<post_process::ShaderInterface<MaterialParameterLayout>, AbiError> {
    post_process::validate_abi(module, info, parameter_layout)
}

#[cfg(feature = "shader-reflect")]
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

#[cfg(all(test, feature = "shader-reflect"))]
mod tests {
    use super::*;

    const BASE: &str = "
@group(0) @binding(0) var scene: texture_2d<f32>;
@group(0) @binding(1) var linear_sampler: sampler;
";
    const FRAG: &str = "
@fragment fn fs_main(@builtin(position) pos: vec4f) -> @location(0) vec4f {
    return textureLoad(scene, vec2i(pos.xy), 0);
}
";

    #[test]
    fn post_process_shader_asset_reflects_user_textures() {
        let shader = PostProcessShaderAsset::from_wgsl(format!(
            "{BASE}
@group(0) @binding(7) var user_tex_0: texture_2d<f32>;
@group(0) @binding(8) var user_tex_1: texture_2d<f32>;
{FRAG}"
        ))
        .unwrap();
        assert_eq!(shader.scene_inputs().user_textures, [true, true]);
        assert_eq!(shader.scene_inputs().textures, [false; 3]);
        assert!(!shader.scene_inputs().view_uniform);
        assert_eq!(
            shader
                .scene_inputs()
                .user_texture_slots()
                .collect::<Vec<_>>(),
            vec![(0, 7), (1, 8)]
        );
    }

    #[test]
    fn post_process_shader_asset_rejects_bad_user_texture_and_binding_9() {
        let bad_type = PostProcessShaderAsset::from_wgsl(format!(
            "{BASE}\n@group(0) @binding(7) var bad: texture_2d<i32>;\n{FRAG}"
        ))
        .unwrap_err();
        assert!(
            matches!(bad_type, PostProcessShaderError::Abi(msg) if msg.contains("@binding(7)"))
        );

        let bad_binding = PostProcessShaderAsset::from_wgsl(format!(
            "{BASE}\n@group(0) @binding(9) var extra: texture_2d<f32>;\n{FRAG}"
        ))
        .unwrap_err();
        assert!(
            matches!(bad_binding, PostProcessShaderError::Abi(msg) if msg.contains("bindings 0 through 8"))
        );
    }
}
