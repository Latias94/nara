use nara_core::Vec2;
use nara_ecs::Component;

use crate::material::Material2dBinding;

/// Mesh hooks use the existing base image, group 1 parameters and group 2 view.
/// A displaced mesh supplies both material_fragment and the ordinary shader function
/// mesh_vertex_displace(position: vec2f, uv: vec2f) -> vec2f returning a local offset.
/// The vertex hook can read material_parameters and the view clock. Picking uses the
/// authored triangles, so use CPU-edited geometry for interactive deformations.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mesh2dMaterialExtension {
    Fragment,
    /// Conservative absolute local displacement per axis for view culling.
    VertexDisplacement {
        max_offset: Vec2,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebGpuFallbackPolicy {
    /// Keep drawing stock geometry when the requested pipeline is unavailable.
    Stock,
    /// Surface incompatible meshes and device validation failures as render errors.
    Require,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Mesh2dMaterialError {
    #[error("mesh hooks sample only the mesh base image")]
    AdditionalTextures,
    #[error("displacement bounds must be finite and nonnegative")]
    InvalidBounds,
    #[cfg(feature = "shader-reflect")]
    #[error(transparent)]
    Shader(#[from] crate::material::ShaderCompileError),
}

/// Insert alongside Mesh2d. The declaration supplies the alpha mode. Skinned meshes
/// reserve the view slot for their palette and follow the specified fallback policy.
#[derive(Clone, Debug, PartialEq, Component)]
pub struct Mesh2dMaterial {
    binding: Material2dBinding,
    extension: Mesh2dMaterialExtension,
    fallback: WebGpuFallbackPolicy,
}

impl Mesh2dMaterial {
    pub fn new(
        binding: Material2dBinding,
        extension: Mesh2dMaterialExtension,
        fallback: WebGpuFallbackPolicy,
    ) -> Result<Self, Mesh2dMaterialError> {
        if !binding.textures().is_empty() {
            return Err(Mesh2dMaterialError::AdditionalTextures);
        }
        if let Mesh2dMaterialExtension::VertexDisplacement { max_offset } = extension {
            if !max_offset.is_finite() || max_offset.min_element() < 0.0 {
                return Err(Mesh2dMaterialError::InvalidBounds);
            }
            #[cfg(feature = "shader-reflect")]
            binding.generation().shader().validate_mesh_vertex()?;
        }
        Ok(Self {
            binding,
            extension,
            fallback,
        })
    }

    pub fn binding(&self) -> &Material2dBinding {
        &self.binding
    }

    pub fn extension(&self) -> Mesh2dMaterialExtension {
        self.extension
    }

    pub fn fallback(&self) -> WebGpuFallbackPolicy {
        self.fallback
    }
}
