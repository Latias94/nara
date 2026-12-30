//! Shared sampling/alpha policy and admitted 2D material declarations, values and Shader artifacts.

#[cfg(feature = "material")]
mod asset;
#[cfg(feature = "material")]
pub mod combat_fx;
mod sdf_shape;
mod water_2d;
pub use sdf_shape::{SdfPrimitive2d, SdfShape2d, SdfShapeParams, sdf_shape, sdf_shape_from};
pub use water_2d::{Water2dParams, water_2d};
#[cfg(feature = "material")]
mod declaration;
#[cfg(feature = "wgpu")]
pub(crate) use declaration::MAX_MATERIAL_TEXTURES;
#[cfg(feature = "material")]
mod library;
#[cfg(feature = "runtime")]
mod runtime_loader;
#[cfg(feature = "material")]
mod shader;
#[cfg(all(
    feature = "material-authoring",
    feature = "shader-wesl",
    any(unix, windows)
))]
mod shader_import;
#[cfg(feature = "material")]
mod sprite_shader_format;
#[cfg(any(feature = "sprites", feature = "tiles"))]
mod sprite_value;

#[cfg(feature = "material")]
pub use declaration::{Material2dDeclaration, MaterialTextureDeclaration};
#[cfg(feature = "sprite-source-hydration")]
pub(crate) use library::semantic;
#[cfg(feature = "material")]
pub use library::{
    Material2dGeneration, MaterialShaderInput, Mesh2dMaterialError, Mesh2dMaterialExtension,
    ShaderMaterial2d, WebGpuFallbackPolicy,
};
#[cfg(feature = "shader-reflect")]
pub use library::{
    Material2dLibrary, MaterialShaderInputObservation, MaterialUpdateError,
    PreparedMaterial2dUpdate,
};
pub use nara_asset::image::{AddressMode, FilterMode, SamplerDescriptor};
#[cfg(feature = "material")]
pub use nara_render_core::material::{
    MaterialBindingError, MaterialBindings, MaterialDeclarationError, MaterialParameterKind,
    MaterialParameterLayout, MaterialParameterValue, MaterialParameterValues, MaterialParameters,
    MaterialUniformField, Vec2, Vec3, Vec4,
};
#[cfg(feature = "shader-wesl")]
pub use nara_render_core::shader::WeslSource;
pub use nara_render_data::{AlphaMode, BlendMode};
#[cfg(any(feature = "sprite-render", feature = "sprite-source-hydration"))]
pub(crate) use runtime_loader::register_sprite_material_loader;
#[cfg(feature = "runtime")]
pub use runtime_loader::{Material2dBindingAsset, Material2dLoader, Material2dLoaderError};

#[cfg(feature = "material")]
pub use asset::{Material2dAsset, Material2dAssetError, Shader2dAsset};
#[cfg(feature = "material")]
pub use shader::{
    __STOCK_QUAD_SHADER_SOURCE, __STOCK_VIEW_UNIFORM_BYTES, CookedSpriteShaderError,
    MaterialShaderArtifact, ShaderCompileError,
};
#[cfg(all(
    feature = "material-authoring",
    feature = "shader-wesl",
    any(unix, windows)
))]
pub use shader_import::register_wesl_importers;
#[cfg(any(feature = "sprites", feature = "tiles"))]
pub use sprite_value::SpriteMaterial;

#[cfg(feature = "material")]
use sprite_shader_format::hash_string;

#[doc(hidden)]
#[cfg(feature = "material")]
pub mod __macro_support {
    pub use crate::material::declaration::*;
    pub use nara_render_core::material::__macro_support::*;
}

pub mod prelude {
    pub use crate::material::{AddressMode, AlphaMode, BlendMode, FilterMode, SamplerDescriptor};
    #[cfg(feature = "material")]
    pub use crate::material::{
        Material2dDeclaration, Material2dGeneration, MaterialBindingError, MaterialBindings,
        MaterialDeclarationError, MaterialParameterKind, MaterialParameterLayout,
        MaterialParameterValue, MaterialParameterValues, MaterialParameters,
        MaterialShaderArtifact, MaterialTextureDeclaration, MaterialUniformField, SdfPrimitive2d,
        SdfShape2d, SdfShapeParams, Shader2dAsset, ShaderCompileError, ShaderMaterial2d,
        Water2dParams, combat_fx, sdf_shape, sdf_shape_from, water_2d,
    };
    #[cfg(feature = "shader-reflect")]
    pub use crate::material::{Material2dLibrary, MaterialUpdateError, PreparedMaterial2dUpdate};
}

#[cfg(test)]
#[path = "../../tests/unit/material/tests.rs"]
mod tests;
