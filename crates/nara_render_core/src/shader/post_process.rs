use std::sync::Arc;

use naga::{
    AddressSpace, Binding, BuiltIn, EntryPoint, ImageClass, ImageDimension, Module, Scalar,
    ScalarKind, ShaderStage, Span, TypeInner, VectorSize, valid::ModuleInfo,
};

use crate::material::{MaterialParameterLayout, MaterialUniformField, shader::parameter_kind};

use super::{MAX_SHADER_SOURCE_BYTES, wgsl};

/// Immutable WGSL for one fullscreen post-process effect.
///
/// The shader declares `fs_main` with a `@builtin(position)` `vec4f` input and a
/// `@location(0)` `vec4f` result. The source texture, linear sampler and optional
/// parameter struct occupy bindings 0, 1 and 2 of group 0. The struct supports `f32`,
/// `i32`, `u32`, and two-, three-, or four-component `f32` vectors. Group 0 resources
/// are fragment-only. An optional `vs_main` takes the vertex index and returns the clip-space
/// position. The renderer supplies its stock fullscreen triangle when `vs_main` is absent.
#[derive(Clone, Debug)]
pub struct PostProcessShaderAsset(Arc<ShaderData>);

#[derive(Debug)]
struct ShaderData {
    wgsl: String,
    hash: blake3::Hash,
    interface: ShaderInterface,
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

fn inspect(source: &str) -> Result<ShaderInterface, PostProcessShaderError> {
    check_source_size(source.len())?;
    let module = wgsl::parse_wgsl(source).map_err(PostProcessShaderError::Wgsl)?;
    let info = wgsl::validate_wgsl(&module, source).map_err(PostProcessShaderError::Wgsl)?;
    validate_abi(&module, &info)
        .map_err(|error| PostProcessShaderError::Abi(error.diagnostic(source, |_| None)))
}

#[derive(Debug)]
pub(super) struct ShaderInterface {
    custom_vertex: bool,
    parameters: Option<MaterialParameterLayout>,
}

pub(super) struct AbiError {
    reason: String,
    span: Span,
}

impl AbiError {
    fn new(reason: impl Into<String>, span: Span) -> Self {
        Self {
            reason: reason.into(),
            span,
        }
    }

    pub(super) fn diagnostic(
        self,
        source: &str,
        origin: impl FnOnce(usize) -> Option<String>,
    ) -> String {
        let diagnostic = match self.span.to_range() {
            Some(range) => {
                let location = origin(range.start).unwrap_or_else(|| {
                    let location = self.span.location(source);
                    format!("WGSL {}:{}", location.line_number, location.line_position)
                });
                format!("{location}: {}", self.reason)
            }
            None => self.reason,
        };
        wgsl::bounded_diagnostic(diagnostic)
    }
}

pub(super) fn validate_abi(
    module: &Module,
    info: &ModuleInfo,
) -> Result<ShaderInterface, AbiError> {
    if let Some((handle, _)) = module.overrides.iter().next() {
        return Err(AbiError::new(
            "post-process shaders cannot declare overrides",
            module.overrides.get_span(handle),
        ));
    }

    let mut fragment = false;
    let mut vertex = None;
    for (index, entry) in module.entry_points.iter().enumerate() {
        let error = |reason| AbiError::new(reason, entry_span(entry));
        match (entry.stage, entry.name.as_str()) {
            (ShaderStage::Fragment, "fs_main") if !fragment => {
                if !fragment_signature(module, entry) {
                    return Err(error(
                        "fs_main must take @builtin(position) vec4<f32> and return @location(0) vec4<f32>",
                    ));
                }
                fragment = true;
            }
            (ShaderStage::Vertex, "vs_main") if vertex.is_none() => {
                if !vertex_signature(module, entry) {
                    return Err(error(
                        "vs_main must take @builtin(vertex_index) u32 and return @builtin(position) vec4<f32>",
                    ));
                }
                vertex = Some(info.get_entry_point(index));
            }
            _ => {
                return Err(error(
                    "only fragment fs_main and optional vertex vs_main are allowed",
                ));
            }
        }
    }
    if !fragment {
        return Err(AbiError::new(
            "post-process shaders require a fragment entry named fs_main",
            module
                .entry_points
                .first()
                .map_or(Span::UNDEFINED, entry_span),
        ));
    }

    let mut texture = false;
    let mut sampler = false;
    let mut parameters = None;
    for (handle, variable) in module.global_variables.iter() {
        let span = module.global_variables.get_span(handle);
        let Some(binding) = variable.binding else {
            if variable.space == AddressSpace::Private {
                continue;
            }
            return Err(AbiError::new(
                "only private variables and the fixed group 0 resources are allowed",
                span,
            ));
        };
        if vertex.is_some_and(|entry| !entry[handle].is_empty()) {
            return Err(AbiError::new(
                "vs_main cannot access fragment resources",
                span,
            ));
        }
        let ty = &module.types[variable.ty].inner;
        match (binding.group, binding.binding, variable.space, ty) {
            (
                0,
                0,
                AddressSpace::Handle,
                TypeInner::Image {
                    dim: ImageDimension::D2,
                    arrayed: false,
                    class:
                        ImageClass::Sampled {
                            kind: ScalarKind::Float,
                            multi: false,
                        },
                },
            ) if !texture => texture = true,
            (0, 1, AddressSpace::Handle, TypeInner::Sampler { comparison: false }) if !sampler => {
                sampler = true;
            }
            (
                0,
                2,
                AddressSpace::Uniform,
                TypeInner::Struct {
                    members,
                    span: byte_size,
                },
            ) if parameters.is_none() => {
                parameters = Some(
                    parameter_layout(module, members, *byte_size)
                        .map_err(|reason| AbiError::new(reason, span))?,
                );
            }
            _ => {
                let reason = match (binding.group, binding.binding) {
                    (0, 0) => "expected exactly one texture_2d<f32> at @group(0) @binding(0)",
                    (0, 1) => {
                        "expected exactly one non-comparison sampler at @group(0) @binding(1)"
                    }
                    (0, 2) => "expected at most one uniform struct at @group(0) @binding(2)",
                    _ => "only @group(0) bindings 0, 1 and 2 are allowed",
                };
                return Err(AbiError::new(reason, span));
            }
        }
    }
    if !texture || !sampler {
        return Err(AbiError::new(
            "post-process shaders require a texture_2d<f32> at @group(0) @binding(0) and a sampler at @group(0) @binding(1)",
            Span::UNDEFINED,
        ));
    }
    Ok(ShaderInterface {
        custom_vertex: vertex.is_some(),
        parameters,
    })
}

fn entry_span(entry: &EntryPoint) -> Span {
    entry
        .function
        .body
        .span_iter()
        .find_map(|(_, span)| span.is_defined().then_some(*span))
        .unwrap_or(Span::UNDEFINED)
}

fn fragment_signature(module: &Module, entry: &EntryPoint) -> bool {
    let [arg] = entry.function.arguments.as_slice() else {
        return false;
    };
    matches!(
        arg.binding,
        Some(Binding::BuiltIn(BuiltIn::Position { invariant: false }))
    ) && is_vec4f(&module.types[arg.ty].inner)
        && entry.function.result.as_ref().is_some_and(|result| {
            matches!(
                result.binding,
                Some(Binding::Location {
                    location: 0,
                    blend_src: None,
                    ..
                })
            ) && is_vec4f(&module.types[result.ty].inner)
        })
}

fn vertex_signature(module: &Module, entry: &EntryPoint) -> bool {
    let [arg] = entry.function.arguments.as_slice() else {
        return false;
    };
    arg.binding == Some(Binding::BuiltIn(BuiltIn::VertexIndex))
        && module.types[arg.ty].inner == TypeInner::Scalar(Scalar::U32)
        && entry.function.result.as_ref().is_some_and(|result| {
            matches!(
                result.binding,
                Some(Binding::BuiltIn(BuiltIn::Position { .. }))
            ) && is_vec4f(&module.types[result.ty].inner)
        })
}

fn is_vec4f(ty: &TypeInner) -> bool {
    matches!(
        ty,
        TypeInner::Vector {
            size: VectorSize::Quad,
            scalar: Scalar::F32,
        }
    )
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

#[cfg(test)]
mod tests;
