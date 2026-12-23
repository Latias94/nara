use super::{
    CookedSpriteShaderError, Material2dDeclaration, Material2dGeneration, MaterialDeclarationError,
    MaterialParameterLayout, MaterialParameterValue as Value, MaterialParameterValues,
    MaterialTextureDeclaration, ShaderMaterial2d, shader,
};
use nara_asset::{AssetProductRef, TextureRef};
use nara_core::AssetId;
use nara_render_data::{
    Material2dCodecError, Material2dData, Material2dParameter as Parameter, Material2dProof,
};

/// A shared UTF-8 WGSL hook. Its concrete ABI is supplied by each referencing material.
#[derive(Debug, Clone, Copy)]
pub struct Shader2dAsset<'a>(&'a str);
impl<'a> Shader2dAsset<'a> {
    pub fn from_cooked(bytes: &'a [u8]) -> Result<Self, CookedSpriteShaderError> {
        let source = std::str::from_utf8(bytes)?;
        if source.trim().is_empty()
            || source.len() > nara_render_core::shader::MAX_SHADER_SOURCE_BYTES
        {
            return Err(CookedSpriteShaderError::SourceLength);
        }
        Ok(Self(source))
    }
    pub fn wgsl(self) -> &'a str {
        self.0
    }
}

/// A validated 2D material descriptor with its optional per-declaration Cook proof.
#[derive(Debug, Clone, PartialEq)]
pub struct Material2dAsset {
    data: Material2dData,
    proof: Option<Material2dProof>,
}
impl From<Material2dData> for Material2dAsset {
    fn from(data: Material2dData) -> Self {
        Self { data, proof: None }
    }
}
impl Material2dAsset {
    pub fn shader(&self) -> AssetId {
        self.data.shader()
    }
    pub fn data(&self) -> &Material2dData {
        &self.data
    }
    #[cfg(feature = "material-authoring")]
    pub fn from_ron(source: &str) -> Result<Self, Material2dAssetError> {
        Ok(Material2dData::from_ron(source)?.into())
    }
    pub fn from_cooked(bytes: &[u8]) -> Result<Self, Material2dAssetError> {
        let (data, proof) = Material2dData::from_cooked(bytes)?;
        Ok(Self {
            data,
            proof: Some(proof),
        })
    }
    fn values(&self) -> MaterialParameterValues {
        self.data
            .parameters()
            .iter()
            .map(|(name, v)| {
                (
                    name.clone(),
                    match *v {
                        Parameter::F32(x) => Value::F32(x),
                        Parameter::I32(x) => Value::I32(x),
                        Parameter::U32(x) => Value::U32(x),
                        Parameter::Vec2(x) => Value::Vec2(x),
                        Parameter::Vec3(x) => Value::Vec3(x),
                        Parameter::Vec4(x) => Value::Vec4(x),
                    },
                )
            })
            .collect()
    }
    pub fn declaration(&self) -> Result<Material2dDeclaration, MaterialDeclarationError> {
        let layout = MaterialParameterLayout::packed(&self.values())?;
        let textures = self
            .data
            .textures()
            .keys()
            .enumerate()
            .map(|(i, name)| MaterialTextureDeclaration::new(name, name, 1 + i as u32))
            .collect::<Result<_, _>>()?;
        Material2dDeclaration::new(
            format!("nara.material-2d.{}", self.shader()),
            2,
            self.data.alpha_mode(),
            layout,
            textures,
        )
    }
    #[cfg(feature = "shader-reflect")]
    pub fn cook(&self, shader: Shader2dAsset<'_>) -> Result<Vec<u8>, Material2dAssetError> {
        let proof = shader::compile_proof(&self.declaration()?, shader.wgsl())?;
        Ok(self.data.to_cooked(&proof))
    }
    #[cfg(feature = "shader-reflect")]
    pub fn bind(&self, source: &str) -> Result<ShaderMaterial2d, Material2dAssetError> {
        self.bind_generation(Material2dGeneration::from_shader_source(
            self.declaration()?,
            source,
        )?)
    }
    pub fn bind_cooked_shader(
        &self,
        bytes: &[u8],
    ) -> Result<ShaderMaterial2d, Material2dAssetError> {
        let proof = self.proof.as_ref().ok_or(Material2dCodecError::Format)?;
        let declaration = self.declaration()?;
        let artifact = shader::verify_proof(
            &declaration,
            Shader2dAsset::from_cooked(bytes)?.wgsl(),
            proof,
        )?;
        self.bind_generation(Material2dGeneration::standalone(declaration, artifact))
    }
    fn bind_generation(
        &self,
        generation: Material2dGeneration,
    ) -> Result<ShaderMaterial2d, Material2dAssetError> {
        let textures = self
            .data
            .textures()
            .iter()
            .map(|(name, id)| {
                (
                    name.clone(),
                    TextureRef::product(AssetProductRef::primary(*id)),
                )
            })
            .collect();
        Ok(generation.bind_values(self.values(), textures)?)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Material2dAssetError {
    #[error(transparent)]
    Codec(#[from] Material2dCodecError),
    #[error(transparent)]
    Declaration(#[from] MaterialDeclarationError),
    #[error(transparent)]
    Shader(#[from] super::ShaderCompileError),
    #[error(transparent)]
    CookedShader(#[from] CookedSpriteShaderError),
    #[error(transparent)]
    Binding(#[from] super::MaterialBindingError),
}

#[cfg(all(test, feature = "material-authoring"))]
#[path = "../../tests/unit/material/asset/tests.rs"]
mod tests;
