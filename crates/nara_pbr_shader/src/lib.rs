//! GPU-independent PBR shader sources, material hook ABI, and cooked products.

//! Stock and material base shaders are lowered and validated at build time.

// The build script consumes the shared WESL root through Cargo links metadata.
use nara_render_shaders as _;

#[doc(hidden)]
pub mod builtin {
    include!(concat!(env!("OUT_DIR"), "/builtins.rs"));
}

#[doc(hidden)]
pub mod binding_budget;
mod material3d;
pub mod mtoon;
pub mod pso_manifest;
pub mod replay;
#[cfg(feature = "graph-authoring")]
pub mod shader_graph;
mod stylized_ink;

/// Opts an opaque draw out of receiving clustered decals.
pub const NO_DECAL_RECEIVER_FLAG: u32 = 1 << 6;

/// Cache identity for the stock material bases and default hooks.
#[must_use]
pub fn material_3d_bases_fingerprint() -> [u8; 32] {
    material3d::material_3d_bases_fingerprint().into()
}

#[cfg(all(feature = "authoring", feature = "shader-wesl", any(unix, windows)))]
mod import;

#[cfg(feature = "shader-wesl")]
const NARA_MODULES: &[(&str, &str)] = &[
    ("nara::pbr::brdf", include_str!("../shaders/pbr/brdf.wesl")),
    (
        "nara::pbr::stylized_ink",
        include_str!("../shaders/pbr/stylized_ink.wesl"),
    ),
];

#[cfg(all(feature = "authoring", feature = "shader-wesl", any(unix, windows)))]
pub use import::register_material_3d_wesl_importer;
#[doc(hidden)]
pub use material3d::BuiltinMaterial3d;
#[cfg(feature = "shader-reflect")]
pub use material3d::compile_material_3d;
pub use material3d::{
    CLOUD_SHADOW_BINDING, CompiledMaterial3d, CustomMaterialTextureBinding, DetailLayerIssue,
    MATERIAL_3D_HOOK_ABI_VERSION, Material3dBinding, Material3dBindingKind, Material3dHooks,
    Material3dOptions, Material3dResourceLayout, Material3dViewResources, MaterialLayoutTier,
    Shader3dAsset, Shader3dAssetError, ShaderCompileError, TextureLayoutError, WIND_NOISE_BINDING,
    WIND_SAMPLER_BINDING, resolve_custom_material_textures,
};
#[cfg(feature = "shader-wesl")]
pub use material3d::{compile_material_3d_lowered, compile_material_3d_wesl};
pub use mtoon::{
    MTOON_BINDING_BASE_IMAGE, MTOON_BINDING_BASE_SAMPLER, MTOON_BINDING_EMISSIVE_IMAGE,
    MTOON_BINDING_EMISSIVE_SAMPLER, MTOON_BINDING_MATCAP_IMAGE, MTOON_BINDING_MATCAP_SAMPLER,
    MTOON_BINDING_NORMAL_IMAGE, MTOON_BINDING_NORMAL_SAMPLER, MTOON_BINDING_OUTLINE_WIDTH_IMAGE,
    MTOON_BINDING_OUTLINE_WIDTH_SAMPLER, MTOON_BINDING_PARAMS_UNIFORM, MTOON_BINDING_RIM_IMAGE,
    MTOON_BINDING_RIM_SAMPLER, MTOON_BINDING_SHADE_IMAGE, MTOON_BINDING_SHADE_SAMPLER,
    MTOON_BINDING_SHADING_SHIFT_IMAGE, MTOON_BINDING_SHADING_SHIFT_SAMPLER,
    MTOON_BINDING_UV_ANIM_MASK_IMAGE, MTOON_BINDING_UV_ANIM_MASK_SAMPLER,
    MTOON_FLAG_DERIVATIVE_TANGENT, MTOON_FLAG_HAS_MATCAP_TEX, MTOON_FLAG_HAS_NORMAL_MAP,
    MTOON_FLAG_HAS_OUTLINE_WIDTH_TEX, MTOON_FLAG_HAS_SHADING_SHIFT_TEX,
    MTOON_FLAG_HAS_UV_ANIM_MASK_TEX, MTOON_FLAG_NORMAL_TWO_CHANNEL,
    MTOON_MATERIAL_BASE_PREMULTIPLIED, MTOON_MATERIAL_SHARP_BILINEAR,
    MTOON_MATERIAL_STRAIGHT_BLEND_OUTPUT, MTOON_MATERIAL_USE_VERTEX_COLORS, MTOON_PARAMS_SIZE,
    MTOON_UV_SLOT_BASE, MTOON_UV_SLOT_EMISSIVE, MTOON_UV_SLOT_NORMAL, MTOON_UV_SLOT_OUTLINE_WIDTH,
    MTOON_UV_SLOT_RIM, MTOON_UV_SLOT_SHADE, MTOON_UV_SLOT_SHADING_SHIFT,
    MTOON_UV_SLOT_UV_ANIM_MASK, MToonParams,
};
#[cfg(feature = "authoring")]
pub use pso_manifest::MAX_PSO_MANIFEST_BYTES;
pub use pso_manifest::{
    MAX_PSO_MANIFEST_COOKED_BYTES, PSO_MANIFEST, PSO_MANIFEST_COOKED, PsoAlphaMode, PsoManifest,
    PsoManifestEntry, PsoManifestError, PsoPassMask, stock_shader_digest,
};
pub use stylized_ink::StylizedInkMaterialPreset3d;

#[cfg(all(test, feature = "shader-reflect"))]
#[path = "../tests/unit/webgpu_budget.rs"]
mod webgpu_budget;

mod impostor;
pub use impostor::*;
