//! Bounded WGSL compilation for the stock 2D material interface.

use std::fmt;
use std::sync::Arc;

#[cfg(feature = "shader-reflect")]
use naga::valid::ModuleInfo;
#[cfg(feature = "shader-reflect")]
use naga::{AddressSpace, ScalarKind, TypeInner};
use nara_render_core::material::shader::{SourceByteCount, write_parameter_uniform};
#[cfg(feature = "shader-reflect")]
use nara_render_core::material::{
    MaterialParameterKind,
    shader::{
        has_exact_entry_points, parameter_kind, parse_wgsl, validate_parameter_uniform,
        validate_wgsl,
    },
};
#[cfg(feature = "shader-wesl")]
use nara_render_core::shader::LoweredWesl;
use nara_render_core::shader::MAX_SHADER_SOURCE_BYTES;

#[cfg(feature = "shader-reflect")]
use super::{AlphaMode, hash_string};
use super::{
    declaration::{MATERIAL_BIND_GROUP, MATERIAL_UNIFORM_BINDING, Material2dDeclaration},
    sprite_shader_format::program_digests,
};
use crate::shader::builtin::SPRITE_QUAD_FORWARD_MATERIAL;
use crate::shader::builtin::SPRITE_QUAD_NORMAL_MATERIAL;

#[doc(hidden)]
pub use crate::shader::builtin::SPRITE_QUAD_MATERIAL as __STOCK_QUAD_SHADER_SOURCE;
#[doc(hidden)]
pub const __STOCK_VIEW_UNIFORM_BYTES: u32 = 320;

mod cooked;
#[cfg(feature = "shader-reflect")]
mod interface;

pub use cooked::CookedSpriteShaderError;
#[cfg(feature = "shader-reflect")]
pub(super) use cooked::compile_proof;
pub(super) use cooked::{decode_with_interface, verify_proof};
#[cfg(feature = "shader-reflect")]
use interface::{STOCK_ENTRY_POINTS, is_sampled_texture};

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
    /// The third argument is the original texture UV. During the fragment hook,
    /// `nara_screen_uv` holds the pixel center relative to the viewport, normalized
    /// from top left to bottom right. With `BackBufferSprite2d` on a sprite or
    /// indexed mesh, group 0 samples the latest preceding premultiplied view copy.
    /// The stock entry points are retained verbatim. The declaration generates
    /// `MaterialParameters`, `material_parameters` at group 1 binding 0, and the
    /// declared float-sampled, non-arrayed, non-multisampled 2D textures at group
    /// 1 bindings 1 through 8. Group 0 retains the stock sprite texture/sampler.
    /// The engine supplies `nara_view: NaraView` at group 2 binding 0 with an exact
    /// 320-byte uniform layout. Additional bound resources and entry points reject.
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
    #[cfg(feature = "shader-reflect")]
    pub fn compile(
        declaration: &Material2dDeclaration,
        source: &str,
    ) -> Result<Self, ShaderCompileError> {
        Self::compile_with(declaration, source, compile_wgsl)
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

    #[cfg(feature = "shader-reflect")]
    fn compile_with(
        declaration: &Material2dDeclaration,
        source: &str,
        compile_module: impl Fn(&str) -> Result<(naga::Module, ModuleInfo), ShaderCompileError>,
    ) -> Result<Self, ShaderCompileError> {
        let programs = AssembledMaterialShaders::new(declaration, source)?;
        let interface_digest = programs.validate(declaration, compile_module)?;
        let digest = *blake3::hash(programs.flat.as_bytes()).as_bytes();
        Ok(programs.into_artifact(source, digest, interface_digest))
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

    #[cfg(all(feature = "sprites", feature = "shader-reflect"))]
    pub(crate) fn validate_mesh_vertex(
        &self,
        declaration: &Material2dDeclaration,
    ) -> Result<(), ShaderCompileError> {
        for base in [
            crate::shader::builtin::MESH_DISPLACED_MATERIAL(),
            crate::shader::builtin::MESH_DISPLACED_FORWARD_MATERIAL(),
            crate::shader::builtin::SKIN_DISPLACED_MATERIAL(),
            crate::shader::builtin::SKIN_DISPLACED_FORWARD_MATERIAL(),
            crate::shader::builtin::SKIN_DISPLACED_NORMAL_MATERIAL(),
        ] {
            compile_wgsl(&self.mesh_source(base, declaration)?)?;
        }
        Ok(())
    }

    // Reuse the authored hooks, parameters and texture ABI for the selected mesh entry.
    #[cfg(any(
        all(feature = "sprites", feature = "shader-reflect"),
        all(feature = "sprite-render", feature = "wgpu")
    ))]
    pub(crate) fn mesh_source(
        &self,
        base: &str,
        declaration: &Material2dDeclaration,
    ) -> Result<String, ShaderCompileError> {
        assemble_shader(base, declaration, self.user_source())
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

fn stock_material_bases() -> [&'static str; 3] {
    [
        __STOCK_QUAD_SHADER_SOURCE(),
        SPRITE_QUAD_NORMAL_MATERIAL(),
        SPRITE_QUAD_FORWARD_MATERIAL(),
    ]
}

struct AssembledMaterialShaders {
    flat: String,
    normal: String,
    forward: String,
}

impl AssembledMaterialShaders {
    fn new(declaration: &Material2dDeclaration, source: &str) -> Result<Self, ShaderCompileError> {
        if source.len() > MAX_SHADER_SOURCE_BYTES {
            return Err(ShaderCompileError::SourceLimit(format!(
                "material WGSL exceeds {MAX_SHADER_SOURCE_BYTES} bytes"
            )));
        }
        if source.trim().is_empty() {
            return Err(ShaderCompileError::EmptySource);
        }
        let [flat, normal, forward] = stock_material_bases();
        Ok(Self {
            flat: assemble_shader(flat, declaration, source)?,
            normal: assemble_shader(normal, declaration, source)?,
            forward: assemble_shader(forward, declaration, source)?,
        })
    }

    #[cfg(feature = "shader-reflect")]
    fn validate(
        &self,
        declaration: &Material2dDeclaration,
        compile_module: impl Fn(&str) -> Result<(naga::Module, ModuleInfo), ShaderCompileError>,
    ) -> Result<[u8; 32], ShaderCompileError> {
        let (module, info) = compile_module(&self.flat)?;
        validate_interface(declaration, &module)?;
        validate_opaque_coverage(declaration, &module, &info)?;
        let interface_digest = interface_digest(declaration, &module)?;
        for source in [&self.normal, &self.forward] {
            let (module, info) = compile_module(source)?;
            validate_opaque_coverage(declaration, &module, &info)?;
        }
        Ok(interface_digest)
    }

    fn digests(&self) -> [[u8; 32]; 3] {
        program_digests([&self.flat, &self.normal, &self.forward])
    }

    fn into_artifact(
        self,
        source: &str,
        digest: [u8; 32],
        interface_digest: [u8; 32],
    ) -> MaterialShaderArtifact {
        MaterialShaderArtifact {
            user_source: Arc::from(source),
            source: Arc::from(self.flat),
            #[cfg(all(feature = "wgpu", feature = "sprite-render"))]
            normal_source: Arc::from(self.normal),
            #[cfg(all(feature = "wgpu", feature = "sprite-render"))]
            forward_source: Arc::from(self.forward),
            digest,
            interface_digest,
        }
    }
}

#[cfg(feature = "shader-reflect")]
fn compile_wgsl(source: &str) -> Result<(naga::Module, ModuleInfo), ShaderCompileError> {
    let module = parse_wgsl(source).map_err(ShaderCompileError::Parse)?;
    let info = validate_wgsl(&module, source).map_err(ShaderCompileError::Validation)?;
    Ok((module, info))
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
    #[cfg(feature = "shader-reflect")]
    #[error("material WGSL parse failed: {0}")]
    Parse(String),
    /// Naga rejected the compiled module.
    #[cfg(feature = "shader-reflect")]
    #[error("material WGSL validation failed: {0}")]
    Validation(String),
    /// The actual module did not match the declared stock material contract.
    #[cfg(feature = "shader-reflect")]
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
    if !declaration.parameters().fields().is_empty() {
        write_parameter_uniform(
            writer,
            declaration.parameters(),
            MATERIAL_BIND_GROUP,
            MATERIAL_UNIFORM_BINDING,
        )?;
    }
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

#[cfg(feature = "shader-reflect")]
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

#[cfg(feature = "shader-reflect")]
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
        .any(|(_, value)| value.name.as_deref() != Some("nara_alpha_masked") || value.id.is_some())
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
    let mut expected_bindings = if declaration.parameters().fields().is_empty() {
        0b1011_u16
    } else {
        0b1111_u16
    };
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

#[cfg(feature = "shader-reflect")]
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

#[cfg(feature = "shader-reflect")]
fn unauthorized_binding(binding: &naga::ResourceBinding) -> ShaderCompileError {
    ShaderCompileError::Interface(format!(
        "undeclared resource at group {} binding {}",
        binding.group, binding.binding
    ))
}

#[cfg(feature = "shader-reflect")]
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
            concat!(
                "texture binding must match its declared name and float-sampled, non-arrayed, ",
                "non-multisampled 2D type"
            )
            .to_owned(),
        ));
    }
    Ok(())
}

#[cfg(feature = "shader-reflect")]
fn interface_digest(
    declaration: &Material2dDeclaration,
    module: &naga::Module,
) -> Result<[u8; 32], ShaderCompileError> {
    interface::interface_digest(
        module,
        declaration
            .parameters()
            .fields()
            .iter()
            .map(|field| field.id()),
        |binding| {
            declaration
                .textures()
                .iter()
                .find_map(|texture| (texture.binding() == binding).then_some(texture.id()))
        },
    )
    .map_err(|error| ShaderCompileError::Interface(error.to_owned()))
}

#[cfg(all(test, feature = "shader-reflect"))]
#[path = "../../tests/unit/material/shader/tests.rs"]
mod tests;
