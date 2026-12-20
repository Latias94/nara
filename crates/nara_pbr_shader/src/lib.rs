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
pub mod pso_manifest;
pub mod replay;
pub mod shader_graph;

#[cfg(all(feature = "authoring", feature = "shader-wesl", any(unix, windows)))]
mod import;

#[cfg(feature = "shader-wesl")]
const NARA_MODULES: &[(&str, &str)] =
    &[("nara::pbr::brdf", include_str!("../shaders/pbr/brdf.wesl"))];

#[cfg(all(feature = "authoring", feature = "shader-wesl", any(unix, windows)))]
pub use import::register_material_3d_wesl_importer;
#[doc(hidden)]
pub use material3d::BuiltinMaterial3d;
#[cfg(feature = "shader-reflect")]
pub use material3d::compile_material_3d;
pub use material3d::{
    CLOUD_SHADOW_BINDING, CompiledMaterial3d, DetailLayerIssue, MATERIAL_3D_HOOK_ABI_VERSION,
    Material3dBinding, Material3dBindingKind, Material3dHooks, Material3dOptions,
    Material3dResourceLayout, Material3dShaderAsset, Material3dShaderAssetError,
    Material3dViewResources, MaterialLayoutTier, ShaderCompileError, WIND_NOISE_BINDING,
    WIND_SAMPLER_BINDING,
};
#[cfg(feature = "shader-wesl")]
pub use material3d::{compile_material_3d_lowered, compile_material_3d_wesl};
#[cfg(feature = "authoring")]
pub use pso_manifest::MAX_PSO_MANIFEST_BYTES;
pub use pso_manifest::{
    MAX_PSO_MANIFEST_COOKED_BYTES, PSO_MANIFEST, PSO_MANIFEST_COOKED, PsoAlphaMode, PsoManifest,
    PsoManifestEntry, PsoManifestError, PsoPassMask, stock_shader_digest,
};

#[cfg(all(test, feature = "shader-reflect"))]
#[path = "../tests/unit/webgpu_budget.rs"]
mod webgpu_budget;
