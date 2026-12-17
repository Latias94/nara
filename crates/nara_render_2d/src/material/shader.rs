//! Bounded WGSL compilation for the stock 2D material interface.

use std::fmt;
use std::sync::Arc;

use naga::valid::ModuleInfo;
use naga::{AddressSpace, ImageClass, ImageDimension, ScalarKind, ShaderStage, TypeInner};
use nara_render_core::material::MaterialParameterKind;
use nara_render_core::material::shader::{
    SourceByteCount, has_exact_entry_points, parameter_kind, parse_wgsl,
    validate_parameter_uniform, validate_wgsl, wgsl_type, write_parameter_uniform,
};
#[cfg(feature = "shader-wesl")]
use nara_render_core::shader::LoweredWesl;
use nara_render_core::shader::MAX_SHADER_SOURCE_BYTES;

use super::{
    AlphaMode,
    declaration::{MATERIAL_BIND_GROUP, MATERIAL_UNIFORM_BINDING, Material2dDeclaration},
    hash_string,
};
use crate::shader::builtin::SPRITE_QUAD_FORWARD_MATERIAL;
use crate::shader::builtin::SPRITE_QUAD_NORMAL_MATERIAL;

#[doc(hidden)]
pub use crate::shader::builtin::SPRITE_QUAD_MATERIAL as __STOCK_QUAD_SHADER_SOURCE;
#[doc(hidden)]
pub const __STOCK_VIEW_UNIFORM_BYTES: u32 = 320;
const STOCK_ENTRY_POINTS: [(&str, ShaderStage); 3] = [
    ("vs_main", ShaderStage::Vertex),
    ("fs_main", ShaderStage::Fragment),
    ("fs_opaque", ShaderStage::Fragment),
];

/// Immutable, CPU-validated source for the stock 2D material pipeline.
///
/// This artifact retains the complete assembled WGSL and its observed interface.
/// It owns no GPU objects, device epochs, source files or publication authority.
/// Successful compilation does not prove native GPU pipeline creation.
#[derive(Clone)]
pub struct MaterialShaderArtifact {
    user_source: Arc<str>,
    source: Arc<str>,
    #[cfg(all(feature = "wgpu", feature = "sprite-render"))]
    normal_source: Arc<str>,
    #[cfg(all(feature = "wgpu", feature = "sprite-render"))]
    forward_source: Arc<str>,
    digest: [u8; 32],
    interface_digest: [u8; 32],
}

impl fmt::Debug for MaterialShaderArtifact {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MaterialShaderArtifact")
            .field("user_source", &self.user_source)
            .field("source", &self.source)
            .field("digest", &self.digest)
            .field("interface_digest", &self.interface_digest)
            .finish()
    }
}

impl PartialEq for MaterialShaderArtifact {
    fn eq(&self, other: &Self) -> bool {
        self.user_source == other.user_source
            && self.source == other.source
            && self.digest == other.digest
            && self.interface_digest == other.interface_digest
    }
}

impl Eq for MaterialShaderArtifact {}

impl MaterialShaderArtifact {
    /// Assembles and validates a material against the actual Naga type results.
    ///
    /// `source` supplies ordinary WGSL functions, including
    /// `fn material_fragment(vec4<f32>, vec4<f32>, vec2<f32>) -> vec4<f32>`.
    /// The stock entry points are retained verbatim. The declaration generates
    /// `MaterialParameters`, `material_parameters` at group 1 binding 0, and the
    /// declared float-sampled, non-arrayed, non-multisampled 2D textures at group
    /// 1 bindings 1 through 8. Group 0 retains the stock sprite texture/sampler.
    /// The engine supplies `nara_view: NaraView` at group 2 binding 0 with an exact
    /// 272-byte uniform layout. Additional bound resources and entry points reject.
    /// Resource-free private globals are permitted. Naga owns ordinary WGSL name
    /// scope, including local shadowing. Duplicate stock global declarations reject.
    /// Opaque hooks preserve raster coverage. Blended and additive hooks can discard fragments.
    /// Module-wide directives belong to the stock shader.
    ///
    /// `nara_view.world_to_clip` and `clip_to_world` are the original view's 2D
    /// homogeneous projection matrices. `viewport` is physical `[x, y, width,
    /// height]` in the original world raster (WorldCanvas pixels when configured).
    /// The engine captures view and clock facts together; delayed
    /// execution uses that original sample. Manually authored views without a
    /// CPU clock sample set `clock_available` to zero. Authors must check it and
    /// explicitly choose `real_elapsed`/`real_delta` or
    /// `virtual_elapsed`/`virtual_delta` for real or scaled, pausable time.
    ///
    /// Real, virtual and fixed elapsed seconds are wrapped into
    /// `[0, NARA_TIME_PERIOD_SECONDS)`, where the stock `f32` constant is `3600.0`.
    /// Each corresponding `*_period` and the `frame`, `virtual_frame` and
    /// `fixed_tick` counters are 64-bit unsigned values stored as `[low, high]`
    /// `u32` words. Periods count complete 3,600-second intervals.
    /// `fixed_delta` is the original `FixedTime.delta` of the latest tick;
    /// `fixed_steps` is its original `steps_this_frame`, including zero.
    /// `fixed_timestep`, `time_scale` and `paused` retain the original settings.
    /// `interpolation_alpha` is the original `RenderTime` value.
    /// Availability and pause flags use `0u`/`1u`. `_reserved0`, `_reserved1`, and `_reserved2`
    /// are engine-owned padding. These View values are independent
    /// of authored material parameters and do not create pipeline variants.
    ///
    /// The supplied source and each assembled variant are limited to 1 MiB.
    /// Assembly is counted before allocating its source buffer. Layouts
    /// are limited to 32 fields, 65,536 uniform bytes and eight textures. Compiler
    /// diagnostics retain at most 8,192 UTF-8 bytes.
    ///
    /// Compilation performs no filesystem or GPU work. It uses every Naga
    /// validation flag and no optional shader capabilities.
    ///
    /// # Errors
    ///
    /// Returns an error for empty or excessive source, WGSL parse or validation
    /// failure, or a mismatch between the compiled interface and the declaration.
    pub fn compile(
        declaration: &Material2dDeclaration,
        source: &str,
    ) -> Result<Self, ShaderCompileError> {
        Self::compile_with(declaration, source, |assembled| {
            let module = parse_wgsl(assembled).map_err(ShaderCompileError::Parse)?;
            let info = validate_wgsl(&module, assembled).map_err(ShaderCompileError::Validation)?;
            Ok((module, info))
        })
    }

    #[cfg(feature = "shader-wesl")]
    pub(super) fn compile_lowered_wesl(
        declaration: &Material2dDeclaration,
        lowered: &LoweredWesl,
    ) -> Result<Self, ShaderCompileError> {
        if lowered.has_module_directives() {
            return Err(ShaderCompileError::Interface(
                "material hooks cannot add module-wide shader directives".to_owned(),
            ));
        }
        let source = lowered.wgsl();
        Self::compile_with(declaration, source, |assembled| {
            // write_shader adds one newline after the material hook source.
            let hook_offset = assembled.len() - source.len() - 1;
            let module = lowered
                .parse_assembled(assembled, hook_offset)
                .map_err(ShaderCompileError::Parse)?;
            let info = lowered
                .validate_assembled(&module, assembled, hook_offset)
                .map_err(ShaderCompileError::Validation)?;
            Ok((module, info))
        })
    }

    fn compile_with(
        declaration: &Material2dDeclaration,
        source: &str,
        compile_module: impl Fn(&str) -> Result<(naga::Module, ModuleInfo), ShaderCompileError>,
    ) -> Result<Self, ShaderCompileError> {
        if source.len() > MAX_SHADER_SOURCE_BYTES {
            return Err(ShaderCompileError::SourceLimit(format!(
                "material WGSL exceeds {MAX_SHADER_SOURCE_BYTES} bytes"
            )));
        }
        if source.trim().is_empty() {
            return Err(ShaderCompileError::EmptySource);
        }
        let assembled = assemble_shader(__STOCK_QUAD_SHADER_SOURCE(), declaration, source)?;
        let normal_source = assemble_shader(SPRITE_QUAD_NORMAL_MATERIAL(), declaration, source)?;
        let forward_source = assemble_shader(SPRITE_QUAD_FORWARD_MATERIAL(), declaration, source)?;
        let (module, info) = compile_module(&assembled)?;
        validate_interface(declaration, &module)?;
        validate_opaque_coverage(declaration, &module, &info)?;
        let interface_digest = interface_digest(declaration, &module)?;
        let (normal_module, normal_info) = compile_module(&normal_source)?;
        validate_opaque_coverage(declaration, &normal_module, &normal_info)?;
        let (forward_module, forward_info) = compile_module(&forward_source)?;
        validate_opaque_coverage(declaration, &forward_module, &forward_info)?;
        let digest = *blake3::hash(assembled.as_bytes()).as_bytes();
        Ok(Self {
            user_source: Arc::from(source),
            source: Arc::from(assembled),
            #[cfg(all(feature = "wgpu", feature = "sprite-render"))]
            normal_source: Arc::from(normal_source),
            #[cfg(all(feature = "wgpu", feature = "sprite-render"))]
            forward_source: Arc::from(forward_source),
            digest,
            interface_digest,
        })
    }

    /// Returns the complete stock, generated-declaration and user WGSL source.
    #[must_use]
    pub fn source(&self) -> &str {
        &self.source
    }

    /// Returns the user hook before stock and declaration assembly, as WGSL.
    #[must_use]
    pub fn user_source(&self) -> &str {
        &self.user_source
    }

    #[cfg(all(feature = "wgpu", feature = "sprite-render"))]
    pub(crate) fn normal_shader_source(&self) -> &str {
        &self.normal_source
    }

    #[cfg(all(feature = "wgpu", feature = "sprite-render"))]
    pub(crate) fn forward_shader_source(&self) -> &str {
        &self.forward_source
    }

    /// Returns the BLAKE3 digest of the exact complete source bytes.
    #[must_use]
    pub const fn digest(&self) -> [u8; 32] {
        self.digest
    }

    /// Returns the canonical observed interface and semantic-to-binding mapping.
    ///
    /// This includes resource names, groups, bindings, complete resource types,
    /// uniform member names/types/offsets/span, explicit stable field/texture IDs,
    /// the material fragment signature and the stock entry-point signatures.
    /// The engine-owned View layout, including matrix and counter types, is part
    /// of this interface; current View/time values and authored parameter values
    /// are not. The declaration's binding digest remains material-only.
    /// Function bodies, unrelated helper types and Naga arena handles are excluded.
    #[must_use]
    pub const fn interface_digest(&self) -> [u8; 32] {
        self.interface_digest
    }
}

/// A bounded, inspectable failure to compile a stock 2D material artifact.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ShaderCompileError {
    /// WESL could not resolve, parse or lower the authored source.
    #[cfg(feature = "shader-wesl")]
    #[error("material WESL lowering failed: {0}")]
    Wesl(String),
    /// The supplied material source was empty or whitespace-only.
    #[error("material WGSL source is empty")]
    EmptySource,
    /// The supplied or assembled source exceeded its byte limit.
    #[error("material WGSL source limit: {0}")]
    SourceLimit(String),
    /// Naga could not parse or lower the complete source.
    #[error("material WGSL parse failed: {0}")]
    Parse(String),
    /// Naga rejected the compiled module.
    #[error("material WGSL validation failed: {0}")]
    Validation(String),
    /// The actual module did not match the declared stock material contract.
    #[error("material WGSL interface mismatch: {0}")]
    Interface(String),
}

fn write_shader(
    writer: &mut impl fmt::Write,
    stock: &str,
    declaration: &Material2dDeclaration,
    source: &str,
) -> fmt::Result {
    writer.write_str(stock)?;
    write_parameter_uniform(
        writer,
        declaration.parameters(),
        MATERIAL_BIND_GROUP,
        MATERIAL_UNIFORM_BINDING,
    )?;
    for texture in declaration.textures() {
        writeln!(
            writer,
            "\n@group({MATERIAL_BIND_GROUP}) @binding({})\nvar {}: texture_2d<f32>;",
            texture.binding(),
            texture.name()
        )?;
    }
    writer.write_str("\n")?;
    writer.write_str(source)?;
    writer.write_str("\n")
}

fn assemble_shader(
    stock: &str,
    declaration: &Material2dDeclaration,
    source: &str,
) -> Result<String, ShaderCompileError> {
    let mut counter = SourceByteCount::new(MAX_SHADER_SOURCE_BYTES);
    write_shader(&mut counter, stock, declaration, source).map_err(|_| {
        ShaderCompileError::SourceLimit(format!(
            "assembled material WGSL exceeds {MAX_SHADER_SOURCE_BYTES} bytes"
        ))
    })?;
    let mut assembled = String::with_capacity(counter.bytes());
    write_shader(&mut assembled, stock, declaration, source)
        .map_err(|_| ShaderCompileError::SourceLimit("material WGSL assembly failed".to_owned()))?;
    Ok(assembled)
}

fn validate_opaque_coverage(
    declaration: &Material2dDeclaration,
    module: &naga::Module,
    info: &ModuleInfo,
) -> Result<(), ShaderCompileError> {
    if declaration.alpha_mode() == AlphaMode::Opaque
        && module
            .entry_points
            .iter()
            .enumerate()
            .any(|(index, entry)| {
                matches!(entry.name.as_str(), "fs_opaque" | "fs_coverage_opaque")
                    && info.get_entry_point(index).may_kill
            })
    {
        return Err(ShaderCompileError::Interface(
            "an opaque material fragment must preserve raster coverage".to_owned(),
        ));
    }
    Ok(())
}

fn validate_interface(
    declaration: &Material2dDeclaration,
    module: &naga::Module,
) -> Result<(), ShaderCompileError> {
    if !has_exact_entry_points(module, &STOCK_ENTRY_POINTS) {
        return Err(ShaderCompileError::Interface(
            "only the stock vs_main, fs_main and fs_opaque entry points are permitted".to_owned(),
        ));
    }
    if module
        .overrides
        .iter()
        .any(|(_, value)| value.name.as_deref() != Some("nara_alpha_cutoff") || value.id.is_some())
    {
        return Err(ShaderCompileError::Interface(
            "pipeline override constants are not declared material inputs".to_owned(),
        ));
    }
    let fragment = module
        .functions
        .iter()
        .find_map(|(_, function)| {
            (function.name.as_deref() == Some("material_fragment")).then_some(function)
        })
        .ok_or_else(|| {
            ShaderCompileError::Interface(
                "material_fragment must be an ordinary function".to_owned(),
            )
        })?;
    let expected_arguments = [
        MaterialParameterKind::Vec4,
        MaterialParameterKind::Vec4,
        MaterialParameterKind::Vec2,
    ];
    if fragment.arguments.len() != expected_arguments.len()
        || fragment
            .arguments
            .iter()
            .zip(expected_arguments)
            .any(|(argument, expected)| {
                argument.binding.is_some()
                    || parameter_kind(&module.types[argument.ty].inner) != Some(expected)
            })
        || fragment.result.as_ref().is_none_or(|result| {
            result.binding.is_some()
                || parameter_kind(&module.types[result.ty].inner)
                    != Some(MaterialParameterKind::Vec4)
        })
    {
        return Err(ShaderCompileError::Interface(
            "material_fragment must have signature (vec4<f32>, vec4<f32>, vec2<f32>) -> vec4<f32>"
                .to_owned(),
        ));
    }
    let mut expected_bindings = 0b1111_u16;
    for texture in declaration.textures() {
        expected_bindings |= 1_u16 << (texture.binding() + 3);
    }
    let mut seen_bindings = 0_u16;
    for (_, variable) in module.global_variables.iter() {
        let Some(binding) = &variable.binding else {
            if variable.space != AddressSpace::Private {
                return Err(ShaderCompileError::Interface(
                    "only resource-free private globals may be added to the material".to_owned(),
                ));
            }
            continue;
        };
        let slot = match (binding.group, binding.binding) {
            (0, 0) => {
                validate_texture(module, variable, "sprite_texture")?;
                0
            }
            (0, 1) => {
                if variable.name.as_deref() != Some("sprite_sampler")
                    || variable.space != AddressSpace::Handle
                    || !matches!(
                        module.types[variable.ty].inner,
                        TypeInner::Sampler { comparison: false }
                    )
                {
                    return Err(ShaderCompileError::Interface(
                        "group 0 binding 1 must be the stock non-comparison sprite_sampler"
                            .to_owned(),
                    ));
                }
                1
            }
            (MATERIAL_BIND_GROUP, MATERIAL_UNIFORM_BINDING) => {
                if variable.name.as_deref() != Some("material_parameters")
                    || variable.space != AddressSpace::Uniform
                {
                    return Err(ShaderCompileError::Interface(
                        "group 1 binding 0 must be the material_parameters uniform".to_owned(),
                    ));
                }
                validate_parameter_uniform(declaration.parameters(), module, variable.ty)
                    .map_err(ShaderCompileError::Interface)?;
                2
            }
            (2, 0) => {
                validate_view_uniform(module, variable)?;
                3
            }
            (MATERIAL_BIND_GROUP, texture_binding) => {
                let texture = declaration
                    .textures()
                    .iter()
                    .find(|texture| texture.binding() == texture_binding)
                    .ok_or_else(|| unauthorized_binding(binding))?;
                validate_texture(module, variable, texture.name())?;
                texture_binding + 3
            }
            _ => return Err(unauthorized_binding(binding)),
        };
        let bit = 1_u16 << slot;
        if seen_bindings & bit != 0 {
            return Err(ShaderCompileError::Interface(
                "compiled resource bindings must be unique even when unused".to_owned(),
            ));
        }
        seen_bindings |= bit;
    }
    if seen_bindings != expected_bindings {
        return Err(ShaderCompileError::Interface(
            "compiled shader must contain every stock and declared resource binding".to_owned(),
        ));
    }
    Ok(())
}

fn validate_view_uniform(
    module: &naga::Module,
    variable: &naga::GlobalVariable,
) -> Result<(), ShaderCompileError> {
    use naga::{Scalar, VectorSize};

    if variable.name.as_deref() != Some("nara_view") || variable.space != AddressSpace::Uniform {
        return Err(ShaderCompileError::Interface(
            "group 2 binding 0 must be the engine-owned nara_view uniform".to_owned(),
        ));
    }
    let uniform = &module.types[variable.ty];
    let TypeInner::Struct { members, span } = &uniform.inner else {
        return Err(ShaderCompileError::Interface(
            "nara_view must have struct type NaraView".to_owned(),
        ));
    };
    let float = Scalar {
        kind: ScalarKind::Float,
        width: 4,
    };
    let uint = Scalar {
        kind: ScalarKind::Uint,
        width: 4,
    };
    let matrix = TypeInner::Matrix {
        columns: VectorSize::Tri,
        rows: VectorSize::Tri,
        scalar: float,
    };
    let viewport = TypeInner::Vector {
        size: VectorSize::Quad,
        scalar: float,
    };
    let seconds = TypeInner::Scalar(float);
    let flag = TypeInner::Scalar(uint);
    let words = TypeInner::Vector {
        size: VectorSize::Bi,
        scalar: uint,
    };
    let expected = [
        ("world_to_clip", 0, &matrix),
        ("clip_to_world", 48, &matrix),
        ("viewport", 96, &viewport),
        ("real_elapsed", 112, &seconds),
        ("real_delta", 116, &seconds),
        ("virtual_elapsed", 120, &seconds),
        ("virtual_delta", 124, &seconds),
        ("fixed_elapsed", 128, &seconds),
        ("fixed_delta", 132, &seconds),
        ("fixed_timestep", 136, &seconds),
        ("interpolation_alpha", 140, &seconds),
        ("time_scale", 144, &seconds),
        ("clock_available", 148, &flag),
        ("paused", 152, &flag),
        ("_reserved0", 156, &flag),
        ("frame", 160, &words),
        ("fixed_tick", 168, &words),
        ("real_period", 176, &words),
        ("virtual_period", 184, &words),
        ("fixed_period", 192, &words),
        ("_reserved1", 200, &words),
        ("virtual_frame", 208, &words),
        ("fixed_steps", 216, &flag),
        ("_reserved2", 220, &flag),
    ];
    if uniform.name.as_deref() != Some("NaraView")
        || *span != __STOCK_VIEW_UNIFORM_BYTES
        || members.len() != expected.len() + 1
    {
        return Err(ShaderCompileError::Interface(
            "NaraView must match the engine-owned name, member count and 320-byte span".to_owned(),
        ));
    }
    for (member, (name, offset, inner)) in members.iter().zip(expected) {
        if member.name.as_deref() != Some(name)
            || member.binding.is_some()
            || member.offset != offset
            || &module.types[member.ty].inner != inner
        {
            return Err(ShaderCompileError::Interface(format!(
                "NaraView member {name} must match the engine-owned name, type and offset {offset}"
            )));
        }
    }
    let globals = &members[expected.len()];
    let TypeInner::Struct { members, span: 96 } = &module.types[globals.ty].inner else {
        return Err(ShaderCompileError::Interface(
            "invalid GlobalShaderParams layout".into(),
        ));
    };
    if globals.name.as_deref() != Some("globals")
        || globals.offset != 224
        || globals.binding.is_some()
        || members.len() != 6
        || members
            .iter()
            .zip([
                "wind",
                "wind_motion",
                "wind_tile",
                "climate_weights",
                "environment_scalars",
                "surface_targets",
            ])
            .enumerate()
            .any(|(index, (member, name))| {
                member.name.as_deref() != Some(name)
                    || member.offset != (index as u32) * 16
                    || member.binding.is_some()
                    || module.types[member.ty].inner != viewport
            })
    {
        return Err(ShaderCompileError::Interface(
            "invalid GlobalShaderParams layout".into(),
        ));
    }
    Ok(())
}

fn unauthorized_binding(binding: &naga::ResourceBinding) -> ShaderCompileError {
    ShaderCompileError::Interface(format!(
        "undeclared resource at group {} binding {}",
        binding.group, binding.binding
    ))
}

fn validate_texture(
    module: &naga::Module,
    variable: &naga::GlobalVariable,
    name: &str,
) -> Result<(), ShaderCompileError> {
    if variable.name.as_deref() != Some(name)
        || variable.space != AddressSpace::Handle
        || !is_sampled_texture(&module.types[variable.ty].inner)
    {
        return Err(ShaderCompileError::Interface(
            "texture binding must match its declared name and float-sampled, non-arrayed, non-multisampled 2D type"
                .to_owned(),
        ));
    }
    Ok(())
}

fn is_sampled_texture(inner: &TypeInner) -> bool {
    matches!(
        inner,
        TypeInner::Image {
            dim: ImageDimension::D2,
            arrayed: false,
            class: ImageClass::Sampled {
                kind: ScalarKind::Float,
                multi: false,
            },
        }
    )
}

fn interface_digest(
    declaration: &Material2dDeclaration,
    module: &naga::Module,
) -> Result<[u8; 32], ShaderCompileError> {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"nara.material.shader-interface.v1\0");
    let mut resources: Vec<_> = module
        .global_variables
        .iter()
        .filter_map(|(_, variable)| {
            variable
                .binding
                .as_ref()
                .map(|binding| (binding.group, binding.binding, variable))
        })
        .collect();
    resources.sort_unstable_by_key(|(group, binding, _)| (*group, *binding));
    hasher.update(&(resources.len() as u32).to_le_bytes());
    for (group, binding, variable) in resources {
        hasher.update(&group.to_le_bytes());
        hasher.update(&binding.to_le_bytes());
        hash_string(&mut hasher, variable.name.as_deref().unwrap_or_default());
        match variable.space {
            AddressSpace::Handle => hasher.update(&[0]),
            AddressSpace::Uniform => hasher.update(&[1]),
            _ => {
                return Err(ShaderCompileError::Interface(
                    "unsupported resource address space".to_owned(),
                ));
            }
        };
        hash_type(&mut hasher, module, variable.ty)?;
        if group == MATERIAL_BIND_GROUP {
            if binding == MATERIAL_UNIFORM_BINDING {
                for field in declaration.parameters().fields() {
                    hash_string(&mut hasher, field.id());
                }
            } else {
                let texture = declaration
                    .textures()
                    .iter()
                    .find(|texture| texture.binding() == binding)
                    .ok_or_else(|| {
                        ShaderCompileError::Interface("missing declared texture mapping".to_owned())
                    })?;
                hash_string(&mut hasher, texture.id());
            }
        }
    }
    let fragment = module
        .functions
        .iter()
        .find_map(|(_, function)| {
            (function.name.as_deref() == Some("material_fragment")).then_some(function)
        })
        .ok_or_else(|| {
            ShaderCompileError::Interface("missing material_fragment interface".to_owned())
        })?;
    hash_string(&mut hasher, "material_fragment");
    hash_function(&mut hasher, module, fragment)?;
    for (name, stage) in STOCK_ENTRY_POINTS {
        let entry = module
            .entry_points
            .iter()
            .find(|entry| entry.name == name && entry.stage == stage)
            .ok_or_else(|| {
                ShaderCompileError::Interface("missing stock entry-point interface".to_owned())
            })?;
        hash_string(&mut hasher, name);
        hasher.update(&[if stage == ShaderStage::Vertex { 0 } else { 1 }]);
        hash_function(&mut hasher, module, &entry.function)?;
    }
    Ok(*hasher.finalize().as_bytes())
}

fn hash_function(
    hasher: &mut blake3::Hasher,
    module: &naga::Module,
    function: &naga::Function,
) -> Result<(), ShaderCompileError> {
    hasher.update(&(function.arguments.len() as u32).to_le_bytes());
    for argument in &function.arguments {
        hash_binding(hasher, argument.binding.as_ref())?;
        hash_type(hasher, module, argument.ty)?;
    }
    if let Some(result) = &function.result {
        hasher.update(&[1]);
        hash_binding(hasher, result.binding.as_ref())?;
        hash_type(hasher, module, result.ty)?;
    } else {
        hasher.update(&[0]);
    }
    Ok(())
}

fn hash_type(
    hasher: &mut blake3::Hasher,
    module: &naga::Module,
    handle: naga::Handle<naga::Type>,
) -> Result<(), ShaderCompileError> {
    let ty = &module.types[handle];
    if let Some(kind) = parameter_kind(&ty.inner) {
        hasher.update(&[0]);
        hash_string(hasher, wgsl_type(kind));
        return Ok(());
    }
    match &ty.inner {
        TypeInner::Struct { members, span } => {
            hasher.update(&[1]);
            hash_string(hasher, ty.name.as_deref().unwrap_or_default());
            hasher.update(&span.to_le_bytes());
            hasher.update(&(members.len() as u32).to_le_bytes());
            for member in members {
                hash_string(hasher, member.name.as_deref().unwrap_or_default());
                hasher.update(&member.offset.to_le_bytes());
                hash_binding(hasher, member.binding.as_ref())?;
                hash_type(hasher, module, member.ty)?;
            }
        }
        inner if is_sampled_texture(inner) => {
            hasher.update(&[2]);
            hash_string(hasher, "texture_2d<f32>");
        }
        TypeInner::Sampler { comparison: false } => {
            hasher.update(&[3]);
            hash_string(hasher, "sampler");
        }
        TypeInner::Matrix {
            columns,
            rows,
            scalar:
                naga::Scalar {
                    kind: ScalarKind::Float,
                    width: 4,
                },
        } => {
            hasher.update(&[4, u8::from(*columns), u8::from(*rows)]);
            hash_string(hasher, "f32");
        }
        TypeInner::Vector {
            size,
            scalar:
                naga::Scalar {
                    kind: ScalarKind::Uint,
                    width: 4,
                },
        } => {
            hasher.update(&[5, u8::from(*size)]);
            hash_string(hasher, "u32");
        }
        _ => {
            return Err(ShaderCompileError::Interface(
                "unsupported type in the stock shader interface".to_owned(),
            ));
        }
    }
    Ok(())
}

fn hash_binding(
    hasher: &mut blake3::Hasher,
    binding: Option<&naga::Binding>,
) -> Result<(), ShaderCompileError> {
    use naga::{Binding, BuiltIn, Interpolation, Sampling};

    match binding {
        None => {
            hasher.update(&[0]);
        }
        Some(Binding::BuiltIn(BuiltIn::VertexIndex)) => {
            hasher.update(&[1]);
        }
        Some(Binding::BuiltIn(BuiltIn::Position { invariant })) => {
            hasher.update(&[2, u8::from(*invariant)]);
        }
        Some(Binding::Location {
            location,
            interpolation,
            sampling,
            blend_src,
            per_primitive,
        }) => {
            hasher.update(&[3]);
            hasher.update(&location.to_le_bytes());
            hasher.update(&[match interpolation {
                None => 0,
                Some(Interpolation::Perspective) => 1,
                Some(Interpolation::Linear) => 2,
                Some(Interpolation::Flat) => 3,
                Some(Interpolation::PerVertex) => 4,
            }]);
            hasher.update(&[match sampling {
                None => 0,
                Some(Sampling::Center) => 1,
                Some(Sampling::Centroid) => 2,
                Some(Sampling::Sample) => 3,
                Some(Sampling::First) => 4,
                Some(Sampling::Either) => 5,
            }]);
            if let Some(blend_src) = blend_src {
                hasher.update(&[1]);
                hasher.update(&blend_src.to_le_bytes());
            } else {
                hasher.update(&[0]);
            }
            hasher.update(&[u8::from(*per_primitive)]);
        }
        Some(_) => {
            return Err(ShaderCompileError::Interface(
                "unsupported builtin in the stock shader interface".to_owned(),
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../tests/unit/material/shader/tests.rs"]
mod tests;
