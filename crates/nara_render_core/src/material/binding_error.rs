use nara_asset::AssetHandleId;

use super::MaterialDeclarationError;

/// Material parameters or resources do not match an admitted shader.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum MaterialBindingError {
    #[error("the material shader asset {0:?} is not resident")]
    ShaderNotResident(AssetHandleId),
    #[error("the material shader has no parameter uniform")]
    MissingParameters,
    #[error("the Rust parameter layout differs from the admitted material layout")]
    ParameterLayout,
    #[error("typed and dynamic material parameter encoding disagree")]
    ParameterEncoding,
    #[error(transparent)]
    Parameters(#[from] MaterialDeclarationError),
    #[error("material textures do not match the complete declared field set")]
    TextureFields,
    #[error("group 3 binding {0} is absent from the shader")]
    UnknownBinding(u32),
    #[error("group 3 binding {binding} expects {expected}, received {actual}")]
    Kind {
        binding: u32,
        expected: &'static str,
        actual: &'static str,
    },
    #[error("group 3 binding {binding} requires {kind}")]
    Missing { binding: u32, kind: &'static str },
    #[error("material_parameters requires {expected} bytes, received {actual}")]
    UniformSize { expected: u64, actual: u64 },
    #[error(
        "material_storage requires at least {min_size} bytes and 4-byte alignment, received {actual} bytes"
    )]
    StorageSize { min_size: u64, actual: u64 },
    #[error("group 3 binding {binding} has {size} bytes, exceeding the device limit of {limit}")]
    BufferLimit { binding: u32, size: u64, limit: u64 },
    #[error(
        "group 3 binding {binding} requires one or more array layers with matching dimensions, format, color space, and mip count"
    )]
    ArrayLayers { binding: u32 },
    #[error(
        "group 3 texture binding {binding} exceeds device limits ({width}×{height}, {layers} layers)"
    )]
    TextureLimit {
        binding: u32,
        width: u32,
        height: u32,
        layers: usize,
    },
    #[error("material_parameters has a typed layout, use set_parameters or set_parameter_values")]
    TypedUniform,
}

#[cfg(feature = "wgpu")]
impl From<MaterialBindingError> for crate::gpu::WgpuRenderError {
    fn from(error: MaterialBindingError) -> Self {
        Self::Pass(std::sync::Arc::new(error))
    }
}
