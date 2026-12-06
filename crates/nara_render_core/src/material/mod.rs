//! Shared material parameter types, encase encoding, and WGSL contract helpers.

mod declaration;
mod material3d;
mod parameters;
pub mod pso_manifest;
mod resource_error;
pub mod shader;

pub use declaration::MaterialDeclarationError;
pub use glam::{Vec2, Vec3, Vec4};
#[cfg(feature = "runtime")]
pub use material3d::Material3dShaderLoader;
pub use material3d::{
    CompiledMaterial3d, MATERIAL_3D_HOOK_ABI_VERSION, Material3dBinding, Material3dBindingKind,
    Material3dHooks, Material3dOptions, Material3dResourceLayout, Material3dShaderAsset,
    Material3dShaderAssetError, Material3dShaderError, MaterialLayoutTier, compile_material_3d,
};
#[cfg(all(feature = "authoring", feature = "shader-wesl", any(unix, windows)))]
pub(crate) use material3d::{MAX_MATERIAL_3D_SOURCE_BYTES, material_3d_bases_fingerprint};
#[cfg(feature = "shader-wesl")]
pub use material3d::{compile_material_3d_lowered, compile_material_3d_wesl};
pub use nara_material_derive::MaterialParameters;
pub use parameters::{
    MAX_MATERIAL_PARAMETERS, MAX_MATERIAL_UNIFORM_BYTES, MaterialParameterKind,
    MaterialParameterLayout, MaterialParameterValue, MaterialParameterValues, MaterialParameters,
    MaterialUniformField,
};
#[cfg(feature = "authoring")]
pub use pso_manifest::MAX_PSO_MANIFEST_BYTES;
pub use pso_manifest::{
    MAX_PSO_MANIFEST_COOKED_BYTES, PSO_MANIFEST, PSO_MANIFEST_COOKED, PsoAlphaMode, PsoManifest,
    PsoManifestEntry, PsoManifestError, PsoPassMask, stock_shader_digest,
};
pub use resource_error::Material3dResourceError;

#[doc(hidden)]
pub use declaration::{validate_id, validate_name};

#[doc(hidden)]
pub mod __macro_support {
    pub use super::MaterialDeclarationError;
    pub use super::parameters::*;
    pub use encase;
}
