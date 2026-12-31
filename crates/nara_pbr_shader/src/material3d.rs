//! Versioned material hooks shared by the 3D renderer and headless shader authoring.

#[cfg(feature = "shader-reflect")]
use std::{fmt, sync::LazyLock};

#[cfg(feature = "shader-reflect")]
use naga::{
    Block, Function, Handle, Module, Scalar, ShaderStage, Span, Statement, TypeInner, VectorSize,
    diagnostic_filter::{FilterableTriggeringRule, Severity, StandardFilterableTriggeringRule},
};

use crate::builtin::{
    MTOON, PBR_MATERIAL_FULL, PBR_MATERIAL_FULL_COVERAGE, PBR_MATERIAL_FULL_DEFAULT_HOOKS,
    PBR_MATERIAL_FULL_RESERVED_NAMES, PBR_MATERIAL_FULL_SCENE, PBR_MATERIAL_FULL_SCENE_COVERAGE,
    PBR_MATERIAL_LEAN, PBR_MATERIAL_LEAN_COVERAGE, PBR_MATERIAL_UNLIT, PBR_MATERIAL_UNLIT_COVERAGE,
};
#[cfg(feature = "shader-reflect")]
use crate::builtin::{
    PBR_FALLBACK_FULL, PBR_MATERIAL_FULL_SCENE_RESERVED_NAMES, PBR_MATERIAL_LEAN_RESERVED_NAMES,
    PBR_MATERIAL_UNLIT_RESERVED_NAMES,
};
#[cfg(feature = "shader-reflect")]
use nara_render_frame::shader::wgsl;
#[cfg(feature = "shader-wesl")]
use nara_render_frame::shader::{LoweredWesl, WeslError, WeslSource, lower_wesl};

use nara_render_frame::material::MaterialParameterLayout;
#[cfg(feature = "shader-reflect")]
use nara_render_frame::material::shader::{
    SourceByteCount, has_exact_entry_points, parse_wgsl, write_parameter_uniform,
};

mod bindings;
mod cooked;
mod layout;
#[cfg(feature = "shader-reflect")]
mod replay;
mod tokens;

pub use bindings::{Material3dBinding, Material3dBindingKind, Material3dResourceLayout};
pub use cooked::{Shader3dAsset, Shader3dAssetError};
pub use layout::{
    CustomMaterialTextureBinding, TextureLayoutError, resolve_custom_material_textures,
};

/// ABI version for the exported hook functions and GPU bindings. The cooked loader
/// separately requires the exact current shader base, including the hook input definitions.
pub const MATERIAL_3D_HOOK_ABI_VERSION: u32 = 1;
pub const CLOUD_SHADOW_BINDING: u32 = 17;
pub const WIND_NOISE_BINDING: u32 = 23;
pub const WIND_SAMPLER_BINDING: u32 = 24;

pub(crate) const MAX_MATERIAL_3D_SOURCE_BYTES: usize = 64 * 1024;
#[cfg(feature = "shader-reflect")]
const SCENE_COLOR_BINDINGS: &str = "\
@group(3) @binding(2) var scene_color_image: texture_2d<f32>;
@group(3) @binding(3) var scene_color_sampler: sampler;\n";

#[cfg(feature = "shader-reflect")]
type EntryPoints = Vec<(String, ShaderStage)>;
#[cfg(feature = "shader-reflect")]
static MATERIAL_ENTRY_POINTS: LazyLock<Result<EntryPoints, String>> = LazyLock::new(|| {
    Ok(parse_wgsl(PBR_FALLBACK_FULL())?
        .entry_points
        .into_iter()
        .map(|entry| (entry.name, entry.stage))
        .collect())
});

/// Selects the stock view and material texture layouts for a shader.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "authoring", derive(serde::Deserialize))]
#[repr(u8)]
pub enum MaterialLayoutTier {
    /// Lit, with clearcoat, sheen, transmission, parallax and authored detail maps.
    #[default]
    FullPbr = 0,
    /// Lit, with base color, metallic-roughness, normal, occlusion, and emissive maps.
    LeanPbr = 1,
    /// Unlit, with the base color map and stock emissive factor.
    UnlitCustom = 2,
    /// Native VRM 1.0 MToon shading with dedicated Group 2 maps and `MToonParams` uniform.
    MToon = 3,
}

/// Unsupported inputs for the stock authored detail layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DetailLayerIssue {
    UnsupportedTier(MaterialLayoutTier),
    ScalarAtlasRenderTarget(&'static str),
}

impl DetailLayerIssue {
    pub fn warning(self) -> nara_core::Diagnostic {
        let (code, message) = match self {
            Self::UnsupportedTier(tier) => (
                "render3d.material.detail_requires_full_pbr",
                format!(
                    "DetailLayer3d requires FullPbr. Rendering {tier:?} without authored detail maps."
                ),
            ),
            Self::ScalarAtlasRenderTarget(field) => (
                "render3d.material.detail_render_target",
                format!(
                    "DetailLayer3d.{field} requires an image for the scalar atlas. A render target disables this layer."
                ),
            ),
        };
        nara_core::Diagnostic {
            severity: nara_core::DiagnosticSeverity::Warning,
            code: Some(code.into()),
            message,
            location: None,
        }
    }
}

impl MaterialLayoutTier {
    /// Number of authored material map slots. Full PBR packs scalar layers into one sampled array.
    #[must_use]
    pub const fn material_texture_slots(self) -> usize {
        match self {
            Self::FullPbr => 10,
            Self::LeanPbr => 5,
            Self::UnlitCustom => 1,
            Self::MToon => 9,
        }
    }

    fn shader_base(self) -> &'static str {
        match self {
            Self::FullPbr => PBR_MATERIAL_FULL(),
            Self::LeanPbr => PBR_MATERIAL_LEAN(),
            Self::UnlitCustom => PBR_MATERIAL_UNLIT(),
            Self::MToon => MTOON(),
        }
    }

    #[cfg(feature = "shader-reflect")]
    const fn reserved_names(self) -> &'static [&'static str] {
        match self {
            Self::FullPbr => PBR_MATERIAL_FULL_RESERVED_NAMES,
            Self::LeanPbr => PBR_MATERIAL_LEAN_RESERVED_NAMES,
            Self::UnlitCustom => PBR_MATERIAL_UNLIT_RESERVED_NAMES,
            Self::MToon => &[],
        }
    }
}

pub(crate) fn material_3d_bases_fingerprint() -> blake3::Hash {
    let mut fingerprint = blake3::Hasher::new();
    for base in [
        PBR_MATERIAL_FULL(),
        PBR_MATERIAL_FULL_SCENE(),
        PBR_MATERIAL_LEAN(),
        PBR_MATERIAL_UNLIT(),
        PBR_MATERIAL_FULL_COVERAGE(),
        PBR_MATERIAL_FULL_SCENE_COVERAGE(),
        PBR_MATERIAL_LEAN_COVERAGE(),
        PBR_MATERIAL_UNLIT_COVERAGE(),
    ] {
        fingerprint.update(blake3::hash(base.as_bytes()).as_bytes());
    }
    // Reserved identifiers also affect whether generated shader names are admissible.
    for name in PBR_MATERIAL_FULL_RESERVED_NAMES {
        fingerprint.update(blake3::hash(name.as_bytes()).as_bytes());
    }
    for &(name, source) in PBR_MATERIAL_FULL_DEFAULT_HOOKS {
        fingerprint.update(blake3::hash(name.as_bytes()).as_bytes());
        fingerprint.update(blake3::hash(source.as_bytes()).as_bytes());
    }
    fingerprint.finalize()
}

/// Options compiled into the material identity.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Material3dOptions {
    pub tier: MaterialLayoutTier,
    /// Finite nonnegative world-space expansion of the mesh's culling bounds.
    pub vertex_bounds_padding: f32,
    /// Reserves group 3 bindings 2 and 3 for scene sampling and enables Full PBR transmission.
    pub uses_scene_color: bool,
}

impl Material3dOptions {
    fn canonical(mut self) -> Self {
        if self.vertex_bounds_padding == 0.0 {
            self.vertex_bounds_padding = 0.0;
        }
        self
    }

    /// Whether the selected base shader already includes the transmission and surface view bindings.
    #[must_use]
    pub fn supports_transmission(self) -> bool {
        self.uses_scene_color && self.tier == MaterialLayoutTier::FullPbr
    }

    fn shader_base(self, hooks: Material3dHooks) -> &'static str {
        if hooks.shadow_coverage {
            match self.tier {
                MaterialLayoutTier::FullPbr if self.uses_scene_color => {
                    PBR_MATERIAL_FULL_SCENE_COVERAGE()
                }
                MaterialLayoutTier::FullPbr => PBR_MATERIAL_FULL_COVERAGE(),
                MaterialLayoutTier::LeanPbr => PBR_MATERIAL_LEAN_COVERAGE(),
                MaterialLayoutTier::UnlitCustom => PBR_MATERIAL_UNLIT_COVERAGE(),
                MaterialLayoutTier::MToon => MTOON(),
            }
        } else if self.supports_transmission() {
            PBR_MATERIAL_FULL_SCENE()
        } else {
            self.tier.shader_base()
        }
    }
}

/// The authored hooks in a material. Omitted hooks are supplied by the stock shader.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Material3dHooks {
    pub vertex_displace: bool,
    pub surface_override: bool,
    pub shadow_coverage: bool,
    pub direct_light_custom: bool,
    pub indirect_light_custom: bool,
    pub lighting_custom: bool,
}

#[cfg(feature = "shader-reflect")]
impl Material3dHooks {
    fn record(&mut self, name: &str) {
        match name {
            "vertex_displace" => self.vertex_displace = true,
            "surface_override" => self.surface_override = true,
            "shadow_coverage" => self.shadow_coverage = true,
            "direct_light_custom" => self.direct_light_custom = true,
            "indirect_light_custom" => self.indirect_light_custom = true,
            "lighting_custom" => self.lighting_custom = true,
            _ => {}
        }
    }

    fn contains(self, hook: Hook) -> bool {
        match hook {
            Hook::Vertex => self.vertex_displace,
            Hook::Surface => self.surface_override,
            Hook::ShadowCoverage => self.shadow_coverage,
            Hook::DirectLight => self.direct_light_custom,
            Hook::IndirectLight => self.indirect_light_custom,
            Hook::Lighting => self.lighting_custom,
        }
    }
}

/// Validated, assembled WGSL and the GPU-independent metadata needed to bind it.
#[derive(Debug, Clone)]
pub struct CompiledMaterial3d {
    source: String,
    authored_offset: usize,
    digest: [u8; 32],
    resource_layout: Material3dResourceLayout,
    parameter_layout: Option<MaterialParameterLayout>,
    generated_parameters: bool,
    options: Material3dOptions,
    hooks: Material3dHooks,
    view_resources: Material3dViewResources,
    previous_parameters_binding: Option<u32>,
}

/// Optional renderer bindings referenced by the validated authored declarations.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Material3dViewResources {
    pub cloud_shadow: bool,
    pub wind_field: bool,
    /// A sixth Lean PBR group 3 texture occupies the last WebGPU sampled texture slot.
    pub cloud_slot_occupied: bool,
}

/// Trusted Rust build output for an engine-owned material with a generated uniform layout.
/// The build must validate the assembled WGSL and verify that displacement needs no historical
/// material uniform. Use NM3S decoding for asset bytes.
#[doc(hidden)]
pub struct BuiltinMaterial3d {
    pub source: &'static str,
    pub authored_offset: usize,
    pub digest: [u8; 32],
    pub bindings: &'static [Material3dBinding],
    pub options: Material3dOptions,
    pub hooks: Material3dHooks,
    pub view_resources: Material3dViewResources,
}

impl BuiltinMaterial3d {
    #[must_use]
    pub fn into_compiled(self, parameter_layout: MaterialParameterLayout) -> CompiledMaterial3d {
        CompiledMaterial3d {
            source: self.source.to_owned(),
            authored_offset: self.authored_offset,
            digest: self.digest,
            resource_layout: Material3dResourceLayout::from_builtin(self.bindings),
            parameter_layout: Some(parameter_layout),
            generated_parameters: true,
            options: self.options.canonical(),
            hooks: self.hooks,
            view_resources: self.view_resources,
            previous_parameters_binding: None,
        }
    }
}

type ViewKey = (MaterialLayoutTier, bool, bool, bool, bool, bool, bool);
include!(concat!(env!("OUT_DIR"), "/view_selector.rs"));

#[test]
fn view_matrix_covers_each_compiled_view_once() {
    use std::collections::{HashMap, HashSet};

    let mut views = HashMap::new();
    for (name, source) in crate::builtin::all_builtins() {
        if name.starts_with("PBR_VIEW_") {
            assert!(views.insert(name, source).is_none(), "duplicate {name}");
        }
    }
    let mut keys = HashSet::new();
    for &(key, name) in VIEW_CASES {
        assert!(keys.insert(key), "duplicate {key:?}");
        let source = views.remove(name).expect("missing or repeated view");
        assert!(!source.is_empty());
        assert_eq!(view_shader(key), source, "{name}");
    }
    assert!(views.is_empty());
}

impl CompiledMaterial3d {
    /// Checks authored WGSL member accesses only, excluding the stock shader and default hooks.
    #[must_use]
    pub fn reads_mesh_uv0(&self) -> bool {
        self.source
            .get(self.authored_offset..)
            .is_none_or(tokens::reads_uv0)
    }

    #[must_use]
    pub fn source(&self) -> &str {
        &self.source
    }

    #[must_use]
    pub const fn digest(&self) -> [u8; 32] {
        self.digest
    }

    #[must_use]
    pub const fn resource_layout(&self) -> &Material3dResourceLayout {
        &self.resource_layout
    }

    /// Reflected scalar and vector parameters, or the layout supplied for a typed uniform.
    /// A raw uniform can also be bound through its size in the resource layout.
    #[must_use]
    pub const fn parameter_layout(&self) -> Option<&MaterialParameterLayout> {
        self.parameter_layout.as_ref()
    }

    /// Whether the shader declares stable semantic IDs from a supplied parameter layout.
    #[must_use]
    pub const fn generated_parameters(&self) -> bool {
        self.generated_parameters
    }

    #[must_use]
    pub const fn options(&self) -> Material3dOptions {
        self.options
    }

    #[must_use]
    pub const fn hooks(&self) -> Material3dHooks {
        self.hooks
    }

    #[must_use]
    pub const fn view_resources(&self) -> Material3dViewResources {
        self.view_resources
    }

    /// Returns the motion-only group 3 slot for an authored uniform read by displacement.
    #[doc(hidden)]
    #[must_use]
    pub const fn previous_parameters_binding(&self) -> Option<u32> {
        self.previous_parameters_binding
    }

    /// Assembles the validated hook declarations with the build-time GPU view variant.
    #[must_use]
    pub fn gpu_source(&self, cloud_shadow: bool) -> String {
        // Keep the Cook base canonical. The GPU bases omit the input and evaluation of
        // each unauthored lighting hook, even when the material defines other hooks.
        let base = view_shader((
            self.options.tier,
            (cloud_shadow || self.view_resources.cloud_shadow)
                && !self.view_resources.cloud_slot_occupied,
            self.view_resources.wind_field,
            self.options.supports_transmission(),
            self.hooks.direct_light_custom,
            self.hooks.indirect_light_custom,
            self.hooks.shadow_coverage,
        ));
        let Some(suffix) = self
            .source
            .strip_prefix(self.options.shader_base(self.hooks))
        else {
            // Reject malformed built-in data without splicing unrelated WGSL into the view.
            return String::new();
        };
        [base, suffix].concat()
    }
}

/// A material failed source, hook, or resource layout admission.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ShaderCompileError {
    #[error("runtime 3D shader compilation requires the shader-reflect feature")]
    RequiresShaderReflect,
    #[error("the material extension exceeds 64 KiB")]
    TooLarge,
    #[error(
        "the material extension must keep the stock entry points, declare resources in group 3, and omit pipeline overrides"
    )]
    Interface,
    #[error(
        "material hooks and their helpers must preserve fragment coverage and cannot discard at {location}"
    )]
    FragmentDiscard { location: String },
    #[error("'{name}' is reserved by the stock material shader at {location}")]
    ReservedName { name: String, location: String },
    #[error("{0}")]
    Invalid(String),
    #[error("vertex_bounds_padding must be finite and nonnegative")]
    InvalidVertexBoundsPadding,
    #[error("cloud shadow bindings require a lit material tier")]
    UnlitCloudShadow,
    #[error(".3d.wgsl does not support WESL features")]
    WgslFeatures,
    #[error("custom material resources must be in group 3, found group {group} binding {binding}")]
    BindingGroup { group: u32, binding: u32 },
    #[error("invalid material group 3 binding {binding}: {reason}")]
    InvalidBinding { binding: u32, reason: &'static str },
    #[error(
        "{tier:?} allows {max} group 3 {resource} including any scene color bindings, found {count}"
    )]
    BindingBudget {
        tier: MaterialLayoutTier,
        resource: &'static str,
        max: usize,
        count: usize,
    },
    #[error("{hook} cannot access {name} at group {group} binding {binding} in all of its passes")]
    HookResource {
        hook: &'static str,
        name: String,
        group: u32,
        binding: u32,
    },
    #[error(
        "vertex_displace and its helpers must use textureSampleLevel or textureLoad to read images at {location}"
    )]
    VertexSampling { location: String },
}

/// Compiles an authored WGSL material against hook ABI v1 and the stock mesh and coverage passes.
///
/// `vertex_displace` runs on morphed, skinned, world-transformed vertices in the camera and
/// shadow passes. All hooks receive the unmodified per-instance tint and custom values
/// as instance_color and instance_custom. Its `instance_index` identifies the same draw across those passes.
/// It returns `VertexDisplacement(world_offset, world_normal, world_tangent)`. The offset uses
/// world axes in meters and is applied before the camera-relative projection. It can read shared
/// vertex geometry, `world_wind_noise` with `world_wind_sampler` at `input.wind_uv`, and custom
/// group 3 bindings with vertex visibility. The periodic wind UV includes advection and preserves
/// local vertex detail at large world coordinates.
/// `surface_override` shares its inputs and alpha threshold across color and coverage passes
/// and can read shared draw and surface buffers, stock material maps, and custom bindings.
/// Finite alpha and cutoff values are clamped to `[0, 1]`. Non-finite values use alpha `0`
/// and cutoff `1` in every pass.
/// Optional `fn shadow_coverage(input: ShadowCoverageInput) -> f32` returns the final alpha
/// against the stock cutoff for masked depth and shadow passes. It must reproduce the color
/// pass cutout. Transmission-capable Full PBR shadows still evaluate the surface for metallic.
/// UVs are raw mesh coordinates. `base_color_alpha` includes stock mapping, material and
/// instance tint and enabled vertex colors. Resource access matches `surface_override`.
/// `direct_light_custom` evaluates each contributing light in the lit tiers. Light kinds 0–3
/// denote directional, point, spot, and area lights. Radiance includes attenuation and cookies.
/// Shadow visibility is separate and stock contributions already include it. For an area light,
/// the direction points to the emitter center and radiance integrates the diffuse sample weights.
/// The stock specular term includes the separate area specular sample.
/// `indirect_light_custom` evaluates once per lit fragment. Its incoming irradiance combines
/// ambient, environment, baked, and screen lighting. The stock terms include BRDF and occlusion.
/// Both hooks return outgoing linear diffuse and specular radiance. The renderer still applies
/// its clearcoat and sheen composition, emissive, final color hook, and fog.
/// Sampling in these hooks requires explicit gradients, LOD, or loads. The clustered loop and
/// the branch that selects lit shading can vary across a fragment quad.
/// `lighting_custom` can also access the main pass's view and lighting resources, including
/// `scene_color_image` and `scene_color_sampler` when enabled. Its `screen_uv` is normalized
/// to the bound scene-color texture. `clamp_scene_color_uv` insets to the active viewport's
/// texel centers for both the full attachment and the viewport-local transmission mip chain.
/// `nara_screen_indirect(input)` returns diffuse irradiance and `nara_ambient_occlusion(input)`
/// returns screen-space visibility. Binding 14 is `screen_indirect_ao` (RGB irradiance, A
/// visibility). The helpers read the opaque surface's lighting at the fragment's pixel, including
/// from scene-color hooks. Layouts without the binding return zero irradiance and full visibility.
/// `surface_override` can also read the shared view uniform, including the climate weights in
/// `view.globals`. The camera, depth and shadow passes bind the same environment snapshot.
/// Hook shaders require error-level `derivative_uniformity` diagnostics.
#[cfg(feature = "shader-reflect")]
pub fn compile_material_3d(
    source: &str,
    layout: Option<&MaterialParameterLayout>,
    options: Material3dOptions,
) -> Result<CompiledMaterial3d, ShaderCompileError> {
    compile(source, layout, options, |_| None)
}

/// Lowers WESL, resolves imports, and compiles the material with authored locations in diagnostics.
#[cfg(feature = "shader-wesl")]
pub fn compile_material_3d_wesl(
    source: WeslSource<'_>,
    layout: Option<&MaterialParameterLayout>,
    options: Material3dOptions,
    read_import: impl FnMut(&str, usize) -> Result<String, String>,
) -> Result<CompiledMaterial3d, ShaderCompileError> {
    let lowered =
        lower_wesl(source.with_modules(crate::NARA_MODULES), read_import).map_err(|error| {
            match error {
                WeslError::SourceLimit => ShaderCompileError::TooLarge,
                error => ShaderCompileError::Invalid(error.to_string()),
            }
        })?;
    compile_material_3d_lowered(&lowered, layout, options)
}

/// Compiles a material after project-specific WESL resolution has identified its source files.
#[cfg(feature = "shader-wesl")]
pub fn compile_material_3d_lowered(
    lowered: &LoweredWesl,
    layout: Option<&MaterialParameterLayout>,
    options: Material3dOptions,
) -> Result<CompiledMaterial3d, ShaderCompileError> {
    if lowered.has_module_directives() {
        return Err(ShaderCompileError::Invalid(
            "material hooks cannot add module-wide shader directives".to_owned(),
        ));
    }
    compile(lowered.wgsl(), layout, options, |offset| {
        lowered.location(offset, 0)
    })
}

#[cfg(feature = "shader-reflect")]
fn compile(
    authored: &str,
    layout: Option<&MaterialParameterLayout>,
    options: Material3dOptions,
    origin: impl Fn(usize) -> Option<String>,
) -> Result<CompiledMaterial3d, ShaderCompileError> {
    let options = options.canonical();
    if !options.vertex_bounds_padding.is_finite() || options.vertex_bounds_padding < 0.0 {
        return Err(ShaderCompileError::InvalidVertexBoundsPadding);
    }
    if options.tier == MaterialLayoutTier::MToon {
        return Err(ShaderCompileError::Invalid(
            "MaterialLayoutTier::MToon uses dedicated stock MToon shaders and does not support custom .3d.wesl hooks".to_owned(),
        ));
    }
    if authored.len() > MAX_MATERIAL_3D_SOURCE_BYTES {
        return Err(ShaderCompileError::TooLarge);
    }
    let authored_location = |offset: usize| {
        origin(offset).unwrap_or_else(|| {
            let offset = offset as u32;
            wgsl_location(authored, Span::new(offset, offset))
        })
    };
    let mut hooks = Material3dHooks::default();
    for (declaration, name, _) in tokens::declarations(authored) {
        if declaration == "fn" {
            hooks.record(name);
        }
    }
    let reserved = if hooks.shadow_coverage {
        use crate::builtin::*;
        match options.tier {
            MaterialLayoutTier::FullPbr if options.uses_scene_color => {
                PBR_MATERIAL_FULL_SCENE_COVERAGE_RESERVED_NAMES
            }
            MaterialLayoutTier::FullPbr => PBR_MATERIAL_FULL_COVERAGE_RESERVED_NAMES,
            MaterialLayoutTier::LeanPbr => PBR_MATERIAL_LEAN_COVERAGE_RESERVED_NAMES,
            MaterialLayoutTier::UnlitCustom => PBR_MATERIAL_UNLIT_COVERAGE_RESERVED_NAMES,
            MaterialLayoutTier::MToon => &[],
        }
    } else if options.supports_transmission() {
        PBR_MATERIAL_FULL_SCENE_RESERVED_NAMES
    } else {
        options.tier.reserved_names()
    };
    for (declaration, name, offset) in tokens::declarations(authored) {
        if declaration == "override" {
            return Err(ShaderCompileError::Interface);
        }
        // Preserve the stock sampling name across the switch to explicit POM gradients.
        if name == "textureSample" || reserved.binary_search(&name).is_ok() {
            return Err(ShaderCompileError::ReservedName {
                name: name.to_owned(),
                location: authored_location(offset),
            });
        }
    }
    if let Some((name, offset)) = tokens::specialization_identifier(authored) {
        return Err(ShaderCompileError::ReservedName {
            name: name.to_owned(),
            location: authored_location(offset),
        });
    }
    let base = options.shader_base(hooks);
    let mut count =
        SourceByteCount::new(base.len() + authored.len() + MAX_MATERIAL_3D_SOURCE_BYTES);
    write_shader(
        &mut count,
        authored,
        base,
        layout,
        options.uses_scene_color && !options.supports_transmission(),
        hooks,
    )
    .map_err(|_| ShaderCompileError::TooLarge)?;
    let mut source = String::with_capacity(count.bytes());
    write_shader(
        &mut source,
        authored,
        base,
        layout,
        options.uses_scene_color && !options.supports_transmission(),
        hooks,
    )
    .map_err(|_| ShaderCompileError::TooLarge)?;

    let offset = source.len() - authored.len();
    let assembled_origin = |position: usize| origin(position.checked_sub(offset)?);
    let location = |span: Span| {
        span.to_range()
            .and_then(|range| range.start.checked_sub(offset))
            .map_or_else(|| wgsl_location(&source, span), &authored_location)
    };
    let module = wgsl::parse(&source, assembled_origin).map_err(ShaderCompileError::Invalid)?;
    let expected = MATERIAL_ENTRY_POINTS
        .as_ref()
        .map_err(|error| ShaderCompileError::Invalid(error.clone()))?;
    if !has_exact_entry_points(&module, expected) || !module.overrides.is_empty() {
        return Err(ShaderCompileError::Interface);
    }
    let derivative_uniformity =
        FilterableTriggeringRule::Standard(StandardFilterableTriggeringRule::DerivativeUniformity);
    for (handle, filter) in module.diagnostic_filters.iter() {
        if filter.inner.triggering_rule == derivative_uniformity
            && filter.inner.new_severity != Severity::Error
        {
            return Err(ShaderCompileError::Invalid(format!(
                "material hooks require error-level derivative_uniformity at {}",
                location(module.diagnostic_filters.get_span(handle))
            )));
        }
    }
    let authored_functions = || {
        module.functions.iter().filter(|(handle, _)| {
            module
                .functions
                .get_span(*handle)
                .to_range()
                .is_some_and(|range| range.start >= offset)
        })
    };
    let mut actual_hooks = Material3dHooks::default();
    for name in authored_functions().filter_map(|(_, function)| function.name.as_deref()) {
        actual_hooks.record(name);
    }
    if hooks != actual_hooks {
        return Err(ShaderCompileError::Interface);
    }
    if hooks == Material3dHooks::default() {
        return Err(ShaderCompileError::Invalid(
            "material must define at least one of vertex_displace, surface_override, \
             shadow_coverage, direct_light_custom, indirect_light_custom, or lighting_custom"
                .to_owned(),
        ));
    }
    if options.tier == MaterialLayoutTier::UnlitCustom
        && (hooks.direct_light_custom || hooks.indirect_light_custom)
    {
        return Err(ShaderCompileError::Invalid(
            "direct_light_custom and indirect_light_custom require a lit material tier".to_owned(),
        ));
    }
    let (bindings, parameter_layout) = bindings::reflect(&module, base.len(), options, layout)?;
    // Diagnose discard in authored vertex and fragment helpers even if stage validation would
    // fail first, or if a helper has no callers in this material.
    for (_, function) in authored_functions() {
        if let Some(span) = find_statement_span(&function.body, |statement| {
            matches!(statement, Statement::Kill)
        }) {
            return Err(ShaderCompileError::FragmentDiscard {
                location: location(span),
            });
        }
    }
    let mut checked_hooks = Vec::with_capacity(Hook::ALL.len());
    for hook in Hook::ALL.into_iter().filter(|&hook| hooks.contains(hook)) {
        let handle = hook.check_signature(&module)?;
        if hook == Hook::Vertex
            && let Some(span) = invalid_vertex_sample(&module, handle)
        {
            return Err(ShaderCompileError::VertexSampling {
                location: location(span),
            });
        }
        checked_hooks.push((hook, handle));
    }
    let info =
        wgsl::validate(&module, &source, assembled_origin).map_err(ShaderCompileError::Invalid)?;
    if let Some((handle, function)) =
        authored_functions().find(|(handle, _)| info[*handle].may_kill)
    {
        let span = find_statement_span(&function.body, |statement| {
            matches!(statement, Statement::Call { function, .. } if info[*function].may_kill)
        }).unwrap_or_else(|| module.functions.get_span(handle));
        return Err(ShaderCompileError::FragmentDiscard {
            location: location(span),
        });
    }
    let mut vertex_reads_parameters = false;
    for (hook, handle) in checked_hooks {
        hook.validate_resources(&module, &info[handle])?;
        if hook == Hook::Vertex {
            vertex_reads_parameters = module.global_variables.iter().any(|(global, var)| {
                var.binding
                    .as_ref()
                    .is_some_and(|binding| binding.group == 3 && binding.binding == 0)
                    && !info[handle][global].is_empty()
            });
        }
    }
    let mut view_resources = Material3dViewResources::default();
    for (handle, global) in module.global_variables.iter() {
        let needed = match global.binding.as_ref().map(|b| (b.group, b.binding)) {
            Some((0, CLOUD_SHADOW_BINDING)) => &mut view_resources.cloud_shadow,
            Some((1, 5 | 6)) => &mut view_resources.wind_field,
            _ => continue,
        };
        // Uncalled authored helpers still need their referenced globals to link.
        *needed |= authored_functions().any(|(function, _)| !info[function][handle].is_empty());
    }

    let (resource_layout, occupied) =
        Material3dResourceLayout::validate_abi(bindings, options, view_resources.cloud_shadow)?;
    view_resources.cloud_slot_occupied = occupied;
    let previous_parameters_binding =
        vertex_reads_parameters.then(|| resource_layout.previous_slot());
    let digest = material_digest(&source, options, hooks);
    Ok(CompiledMaterial3d {
        source,
        authored_offset: offset,
        digest,
        resource_layout,
        parameter_layout,
        generated_parameters: layout.is_some(),
        options,
        hooks,
        view_resources,
        previous_parameters_binding,
    })
}

fn material_digest(source: &str, options: Material3dOptions, hooks: Material3dHooks) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"nara.material3d\0");
    hasher.update(&MATERIAL_3D_HOOK_ABI_VERSION.to_le_bytes());
    hasher.update(&[
        options.tier as u8,
        u8::from(options.uses_scene_color),
        u8::from(hooks.vertex_displace),
        u8::from(hooks.surface_override),
        u8::from(hooks.lighting_custom),
        u8::from(hooks.direct_light_custom),
        u8::from(hooks.indirect_light_custom),
    ]);
    // Keep the PSO identity of existing NM3S materials stable.
    if hooks.shadow_coverage {
        hasher.update(b"shadow_coverage");
    }
    hasher.update(&options.vertex_bounds_padding.to_le_bytes());
    hasher.update(source.as_bytes());
    *hasher.finalize().as_bytes()
}

#[cfg(feature = "shader-reflect")]
fn wgsl_location(source: &str, span: Span) -> String {
    let location = span.location(source);
    format!(
        "WGSL line {}, column {}",
        location.line_number, location.line_position
    )
}

#[cfg(feature = "shader-reflect")]
fn write_shader(
    writer: &mut impl fmt::Write,
    authored: &str,
    base: &str,
    layout: Option<&MaterialParameterLayout>,
    scene_color: bool,
    hooks: Material3dHooks,
) -> fmt::Result {
    writer.write_str(base)?;
    if let Some(layout) = layout {
        write_parameter_uniform(writer, layout, 3, 0)?;
    }
    if scene_color {
        writer.write_str(SCENE_COLOR_BINDINGS)?;
    }
    for &(_, default) in PBR_MATERIAL_FULL_DEFAULT_HOOKS.iter().filter(|(name, _)| {
        !Hook::ALL
            .into_iter()
            .any(|hook| hooks.contains(hook) && hook.name() == *name)
    }) {
        writeln!(writer, "{default}")?;
    }
    writer.write_char('\n')?;
    writer.write_str(authored)
}

#[cfg(feature = "shader-reflect")]
#[derive(Clone, Copy, PartialEq, Eq)]
enum Hook {
    Vertex,
    Surface,
    ShadowCoverage,
    DirectLight,
    IndirectLight,
    Lighting,
}

#[cfg(feature = "shader-reflect")]
impl Hook {
    const ALL: [Self; 6] = [
        Self::Vertex,
        Self::Surface,
        Self::ShadowCoverage,
        Self::DirectLight,
        Self::IndirectLight,
        Self::Lighting,
    ];

    const fn name(self) -> &'static str {
        match self {
            Self::Vertex => "vertex_displace",
            Self::Surface => "surface_override",
            Self::ShadowCoverage => "shadow_coverage",
            Self::DirectLight => "direct_light_custom",
            Self::IndirectLight => "indirect_light_custom",
            Self::Lighting => "lighting_custom",
        }
    }

    fn check_signature(self, module: &Module) -> Result<Handle<Function>, ShaderCompileError> {
        let (input_name, output_name) = match self {
            Self::Vertex => ("VertexDisplaceInput", "VertexDisplacement"),
            Self::Surface => ("SurfaceOverrideInput", "SurfaceOverrideOutput"),
            Self::ShadowCoverage => ("ShadowCoverageInput", "f32"),
            Self::DirectLight => ("DirectLightingInput", "DirectLightingOutput"),
            Self::IndirectLight => ("IndirectLightingInput", "IndirectLightingOutput"),
            Self::Lighting => ("LightingCustomInput", "vec3f"),
        };
        if let Some((handle, function)) = module
            .functions
            .iter()
            .find(|(_, function)| function.name.as_deref() == Some(self.name()))
            && let [input] = function.arguments.as_slice()
            && input.binding.is_none()
            && module.types[input.ty].name.as_deref() == Some(input_name)
            && function.result.as_ref().is_some_and(|result| {
                result.binding.is_none()
                    && match self {
                        Self::ShadowCoverage => matches!(
                            module.types[result.ty].inner,
                            TypeInner::Scalar(Scalar::F32)
                        ),
                        Self::Lighting => matches!(
                            module.types[result.ty].inner,
                            TypeInner::Vector {
                                size: VectorSize::Tri,
                                scalar: Scalar::F32,
                            }
                        ),
                        _ => module.types[result.ty].name.as_deref() == Some(output_name),
                    }
            })
        {
            return Ok(handle);
        }
        Err(ShaderCompileError::Invalid(format!(
            "expected fn {}(input: {input_name}) -> {output_name}",
            self.name(),
        )))
    }

    fn validate_resources(
        self,
        module: &Module,
        info: &naga::valid::FunctionInfo,
    ) -> Result<(), ShaderCompileError> {
        for (handle, global) in module.global_variables.iter() {
            if let Some(binding) = &global.binding
                && !info[handle].is_empty()
                && !self.allows_binding(binding.group, binding.binding)
            {
                return Err(ShaderCompileError::HookResource {
                    hook: self.name(),
                    name: global.name.clone().unwrap_or_default(),
                    group: binding.group,
                    binding: binding.binding,
                });
            }
        }
        Ok(())
    }

    const fn allows_binding(self, group: u32, binding: u32) -> bool {
        match self {
            Self::Vertex => matches!((group, binding), (1, 0 | 1 | 4..=6) | (3, 0 | 1 | 4..)),
            Self::Surface | Self::ShadowCoverage => matches!(
                (group, binding),
                (0, 0) | (1, 0 | 3) | (2, _) | (3, 0 | 1 | 4..)
            ),
            Self::DirectLight | Self::IndirectLight | Self::Lighting => match group {
                0 => !matches!(binding, 2 | 3 | 6),
                3 => true,
                _ => Self::Surface.allows_binding(group, binding),
            },
        }
    }
}

#[cfg(feature = "shader-reflect")]
fn invalid_vertex_sample(module: &Module, hook: Handle<Function>) -> Option<Span> {
    let mut visited = vec![false; module.functions.len()];
    let mut pending = vec![hook];
    while let Some(handle) = pending.pop() {
        if std::mem::replace(&mut visited[handle.index()], true) {
            continue;
        }
        let function = &module.functions[handle];
        for (expression, expr) in function.expressions.iter() {
            if let naga::Expression::ImageSample { level, gather, .. } = expr
                && (gather.is_some() || !matches!(level, naga::SampleLevel::Exact(_)))
            {
                return Some(function.expressions.get_span(expression));
            }
        }
        visit_statements(&function.body, &mut |statement, _| {
            if let Statement::Call { function, .. } = statement {
                pending.push(*function);
            }
        });
    }
    None
}

#[cfg(feature = "shader-reflect")]
fn find_statement_span(block: &Block, mut matches: impl FnMut(&Statement) -> bool) -> Option<Span> {
    let mut found = None;
    visit_statements(block, &mut |statement, span| {
        if found.is_none() && matches(statement) {
            found = Some(span);
        }
    });
    found
}

#[cfg(feature = "shader-reflect")]
fn visit_statements(block: &Block, visit: &mut impl FnMut(&Statement, Span)) {
    let mut pending = vec![block.span_iter()];
    while let Some(statements) = pending.last_mut() {
        let Some((statement, &span)) = statements.next() else {
            pending.pop();
            continue;
        };
        visit(statement, span);
        match statement {
            Statement::Block(block) => pending.push(block.span_iter()),
            Statement::If { accept, reject, .. } => {
                pending.extend([reject.span_iter(), accept.span_iter()]);
            }
            Statement::Switch { cases, .. } => {
                pending.extend(cases.iter().rev().map(|case| case.body.span_iter()));
            }
            Statement::Loop {
                body, continuing, ..
            } => {
                pending.extend([continuing.span_iter(), body.span_iter()]);
            }
            _ => {}
        }
    }
}

#[cfg(all(test, feature = "shader-reflect"))]
#[path = "../tests/unit/material3d.rs"]
mod tests;
