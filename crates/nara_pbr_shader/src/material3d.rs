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
pub const MATERIAL_3D_HOOK_ABI_VERSION: u32 = 2;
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

    fn shader_base(self, hooks: Material3dHooks) -> std::borrow::Cow<'static, str> {
        let base = if hooks.shadow_coverage {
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
        };
        hooks.link_base(base)
    }
}

/// The authored hooks in a material. Omitted hooks are supplied by the stock shader.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Material3dHooks {
    pub vertex_displace: bool,
    pub surface_override: bool,
    pub shadow_coverage: bool,
    pub shadow_receiver_offset: bool,
    pub direct_light_custom: bool,
    pub indirect_light_custom: bool,
    pub lighting_custom: bool,
}

impl Material3dHooks {
    // The build catalogue emits a complete default receiver in each lit base. Remove its
    // declaration only for an authored replacement, identically at Cook, load and GPU replay.
    fn link_base(self, base: &str) -> std::borrow::Cow<'_, str> {
        if self.shadow_receiver_offset
            && let Some(range) = tokens::receiver_declaration(base)
        {
            return [&base[..range.start], &base[range.end..]].concat().into();
        }
        base.into()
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
            .strip_prefix(self.options.shader_base(self.hooks).as_ref())
        else {
            // Reject malformed built-in data without splicing unrelated WGSL into the view.
            return String::new();
        };
        [self.hooks.link_base(base).as_ref(), suffix].concat()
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

#[cfg(feature = "shader-reflect")]
mod compile;
#[cfg(feature = "shader-reflect")]
pub use compile::compile_material_3d;
#[cfg(feature = "shader-reflect")]
use compile::visit_statements;
#[cfg(feature = "shader-wesl")]
pub use compile::{compile_material_3d_lowered, compile_material_3d_wesl};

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
    if hooks.shadow_receiver_offset {
        hasher.update(b"shadow_receiver_offset");
    }
    if hooks.shadow_coverage {
        hasher.update(b"shadow_coverage");
    }
    hasher.update(&options.vertex_bounds_padding.to_le_bytes());
    hasher.update(source.as_bytes());
    *hasher.finalize().as_bytes()
}

#[cfg(all(test, feature = "shader-reflect"))]
#[path = "../tests/unit/material3d.rs"]
mod tests;
