//! GPU-independent PBR shader sources, material hook ABI, and cooked products.

//! Stock and material base shaders are lowered and validated at build time.

#[doc(hidden)]
pub mod builtin {
    include!(concat!(env!("OUT_DIR"), "/builtins.rs"));
}

#[doc(hidden)]
pub mod binding_budget;
#[cfg(feature = "runtime")]
pub mod material;
mod material3d;
pub mod pso_manifest;

#[cfg(all(feature = "authoring", feature = "shader-wesl", any(unix, windows)))]
mod import;

#[cfg(feature = "shader-wesl")]
const NARA_MODULES: &[(&str, &str)] =
    &[("nara::pbr::brdf", include_str!("../shaders/pbr/brdf.wesl"))];

#[cfg(all(feature = "authoring", feature = "shader-wesl", any(unix, windows)))]
pub use import::register_material_3d_wesl_importer;
pub use material3d::{
    CLOUD_SHADOW_BINDING, CompiledMaterial3d, MATERIAL_3D_HOOK_ABI_VERSION, Material3dBinding,
    Material3dBindingKind, Material3dHooks, Material3dOptions, Material3dResourceLayout,
    Material3dShaderAsset, Material3dShaderAssetError, Material3dViewResources, MaterialLayoutTier,
    ShaderCompileError, WIND_NOISE_BINDING, WIND_SAMPLER_BINDING, compile_material_3d,
};
#[cfg(feature = "shader-wesl")]
pub use material3d::{compile_material_3d_lowered, compile_material_3d_wesl};
#[cfg(feature = "authoring")]
pub use pso_manifest::MAX_PSO_MANIFEST_BYTES;
pub use pso_manifest::{
    MAX_PSO_MANIFEST_COOKED_BYTES, PSO_MANIFEST, PSO_MANIFEST_COOKED, PsoAlphaMode, PsoManifest,
    PsoManifestEntry, PsoManifestError, PsoPassMask, stock_shader_digest,
};

#[cfg(test)]
#[path = "../tests/unit/webgpu_budget.rs"]
mod webgpu_budget;
