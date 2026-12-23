use super::ShaderMaterial2d;
use nara_core::Vec2;
/// Mesh hooks use group 0 for the base image and sampler and group 1 for parameters
/// and additional textures. Group 2 holds the view at binding 0 and the optional
/// read-only joint palette at binding 1. Group 3 is reserved for lighting.
/// A displaced mesh supplies both material_fragment and the ordinary shader function
/// mesh_vertex_displace(position: vec2f, uv: vec2f) -> vec2f returning a local offset.
/// Skinning runs first. The hook receives the posed local position and original UV.
/// Its offset is added before the instance transform. It can read material_parameters,
/// the view clock and declared textures via explicit-LOD sampling. Picking uses the
/// authored triangles, so use CPU-edited geometry for interactive deformations.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mesh2dMaterialExtension {
    Fragment,
    /// Conservative absolute local displacement per axis for view culling.
    VertexDisplacement {
        max_offset: Vec2,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WebGpuFallbackPolicy {
    /// Keep drawing stock geometry when the requested pipeline is unavailable.
    Stock,
    /// Surface incompatible meshes and device validation failures as render errors.
    Require,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Mesh2dMaterialError {
    #[error("displacement bounds must be finite and nonnegative")]
    InvalidBounds,
    #[cfg(all(feature = "sprites", feature = "shader-reflect"))]
    #[error(transparent)]
    Shader(#[from] crate::material::ShaderCompileError),
}

impl ShaderMaterial2d {
    pub fn with_vertex_displacement(self, max_offset: Vec2) -> Result<Self, Mesh2dMaterialError> {
        self.with_mesh_extension(Mesh2dMaterialExtension::VertexDisplacement { max_offset })
    }
    pub fn with_mesh_extension(
        mut self,
        extension: Mesh2dMaterialExtension,
    ) -> Result<Self, Mesh2dMaterialError> {
        if let Mesh2dMaterialExtension::VertexDisplacement { max_offset } = extension {
            if !max_offset.is_finite() || max_offset.min_element() < 0.0 {
                return Err(Mesh2dMaterialError::InvalidBounds);
            }
            #[cfg(all(feature = "sprites", feature = "shader-reflect"))]
            self.generation()
                .shader()
                .validate_mesh_vertex(self.generation().declaration())?;
        }
        self.extension = extension;
        Ok(self)
    }
    #[must_use]
    pub fn with_webgpu_fallback(mut self, policy: WebGpuFallbackPolicy) -> Self {
        self.fallback = policy;
        self
    }
    pub fn extension(&self) -> Mesh2dMaterialExtension {
        self.extension
    }

    pub fn fallback(&self) -> WebGpuFallbackPolicy {
        self.fallback
    }
}
