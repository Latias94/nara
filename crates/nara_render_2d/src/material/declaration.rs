//! Validated material identity and the bounded stock 2D binding contract.

use std::collections::BTreeSet;

use nara_render_core::material::{
    MaterialBindings, MaterialDeclarationError, MaterialParameterKind, MaterialParameterLayout,
    MaterialParameters, validate_id, validate_name,
};

use super::{AlphaMode, hash_string};

pub use super::sprite_shader_format::{MATERIAL_BIND_GROUP, MATERIAL_UNIFORM_BINDING};
/// The maximum number of additional sampled 2D textures in a material.
pub const MAX_MATERIAL_TEXTURES: usize = 8;

/// A stable texture identity paired with its actual WGSL global name and binding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MaterialTextureDeclaration {
    id: String,
    name: String,
    binding: u32,
}

impl MaterialTextureDeclaration {
    /// Declares a texture at binding 1 through 8 of the material bind group.
    ///
    /// `id` is persistent semantic identity; `name` is the shader symbol. Renaming
    /// the shader symbol does not change the texture's semantic identity.
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        binding: u32,
    ) -> Result<Self, MaterialDeclarationError> {
        let id = id.into();
        let name = name.into();
        validate_id(&id, "texture")?;
        validate_name(&name, "texture")?;
        if !(1..=MAX_MATERIAL_TEXTURES as u32).contains(&binding) {
            return Err(MaterialDeclarationError::InvalidTextureBinding { id, binding });
        }
        Ok(Self { id, name, binding })
    }

    /// Returns the persistent semantic identity.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Returns the actual WGSL global name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the binding within [`MATERIAL_BIND_GROUP`].
    #[must_use]
    pub const fn binding(&self) -> u32 {
        self.binding
    }
}

/// A material family's semantic declaration and concrete uniform/texture ABI.
///
/// Construction checks bounded declaration data. Admission must additionally join
/// this complete layout with the actual Naga shader interface before GPU use.
/// The same constructor accepts layouts from Rust parameters or a shader author.
/// The engine-owned group 2 View uniform is outside this authored declaration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Material2dDeclaration {
    id: String,
    version: u32,
    alpha_mode: AlphaMode,
    parameters: MaterialParameterLayout,
    textures: Vec<MaterialTextureDeclaration>,
    semantic_digest: [u8; 32],
    binding_digest: [u8; 32],
}

impl Material2dDeclaration {
    /// Validates a material family, its nonzero version and texture declarations.
    pub fn new(
        id: impl Into<String>,
        version: u32,
        alpha_mode: AlphaMode,
        parameters: MaterialParameterLayout,
        textures: Vec<MaterialTextureDeclaration>,
    ) -> Result<Self, MaterialDeclarationError> {
        let id = id.into();
        validate_id(&id, "material")?;
        if version == 0 {
            return Err(MaterialDeclarationError::InvalidVersion(version));
        }
        if textures.len() > MAX_MATERIAL_TEXTURES {
            return Err(MaterialDeclarationError::TooManyTextures {
                count: textures.len(),
                max: MAX_MATERIAL_TEXTURES,
            });
        }
        let mut ids = BTreeSet::new();
        let mut names = BTreeSet::new();
        let mut bindings = BTreeSet::new();
        for texture in &textures {
            if !ids.insert(texture.id()) {
                return Err(MaterialDeclarationError::DuplicateTextureId(
                    texture.id.clone(),
                ));
            }
            if !names.insert(texture.name()) {
                return Err(MaterialDeclarationError::DuplicateTextureName(
                    texture.name.clone(),
                ));
            }
            if !bindings.insert(texture.binding) {
                return Err(MaterialDeclarationError::DuplicateTextureBinding(
                    texture.binding,
                ));
            }
        }
        let mut declaration = Self {
            id,
            version,
            alpha_mode,
            parameters,
            textures,
            semantic_digest: [0; 32],
            binding_digest: [0; 32],
        };
        declaration.semantic_digest = declaration.compute_semantic_digest();
        declaration.binding_digest = declaration.compute_binding_digest();
        Ok(declaration)
    }

    /// Builds the same declaration using a typed parameter layout from encase.
    pub fn from_parameters<T: MaterialParameters>(
        id: impl Into<String>,
        version: u32,
        alpha_mode: AlphaMode,
        textures: Vec<MaterialTextureDeclaration>,
    ) -> Result<Self, MaterialDeclarationError> {
        Self::new(id, version, alpha_mode, T::parameter_layout()?, textures)
    }

    /// Assigns consecutive texture slots after the parameter uniform.
    pub fn try_from_bindings<B: MaterialBindings>(
        id: impl Into<String>,
        version: u32,
        alpha_mode: AlphaMode,
    ) -> Result<Self, MaterialDeclarationError> {
        if B::TEXTURES.len() > MAX_MATERIAL_TEXTURES {
            return Err(MaterialDeclarationError::TooManyTextures {
                count: B::TEXTURES.len(),
                max: MAX_MATERIAL_TEXTURES,
            });
        }
        let textures = B::TEXTURES
            .iter()
            .enumerate()
            .map(|(index, field)| {
                MaterialTextureDeclaration::new(field.id, field.name, 1 + index as u32)
            })
            .collect::<Result<_, _>>()?;
        Self::from_parameters::<B::Parameters>(id, version, alpha_mode, textures)
    }

    /// Returns the persistent material family identity.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Returns the author's explicit semantic schema version.
    #[must_use]
    pub const fn version(&self) -> u32 {
        self.version
    }

    /// Returns the draw's alpha behavior.
    #[must_use]
    pub const fn alpha_mode(&self) -> AlphaMode {
        self.alpha_mode
    }

    /// Returns the concrete uniform layout.
    #[must_use]
    pub const fn parameters(&self) -> &MaterialParameterLayout {
        &self.parameters
    }

    /// Returns the declared textures in author-supplied order.
    #[must_use]
    pub fn textures(&self) -> &[MaterialTextureDeclaration] {
        &self.textures
    }

    /// Fingerprints material identity, version, alpha and stable parameter/texture IDs.
    ///
    /// Fields are sorted by semantic ID. Shader names, field order, byte offsets,
    /// texture bindings and Rust type identity are excluded. A shader-symbol rename
    /// or ABI relocation therefore preserves this digest when semantics are unchanged.
    /// The digest is computed once during construction.
    #[must_use]
    pub const fn semantic_digest(&self) -> [u8; 32] {
        self.semantic_digest
    }

    /// Fingerprints actual uniform size, field names/types/offsets and texture bindings.
    ///
    /// The material group and uniform binding are included. Semantic IDs, version,
    /// alpha and shader source are excluded. A pipeline key must separately include
    /// alpha behavior and the compiled shader fingerprint. The digest is computed
    /// once during construction. The engine-owned View layout belongs to the
    /// compiled Shader interface digest; captured View/time values are excluded
    /// from both digests and do not create pipeline variants.
    #[must_use]
    pub const fn binding_digest(&self) -> [u8; 32] {
        self.binding_digest
    }

    /// Bind the observed interface to the exact declaration, including coverage policy.
    pub fn proof_digest(&self, interface: [u8; 32]) -> [u8; 32] {
        let mut hash = blake3::Hasher::new();
        hash.update(b"nara.material-2d.proof.v1");
        hash.update(&self.semantic_digest);
        hash.update(&self.binding_digest);
        hash.update(&interface);
        *hash.finalize().as_bytes()
    }

    fn compute_semantic_digest(&self) -> [u8; 32] {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"nara.material.semantic.v1\0");
        hash_string(&mut hasher, &self.id);
        hasher.update(&self.version.to_le_bytes());
        let (coverage, blend_or_cutoff) = self.alpha_mode.key();
        hasher.update(&[coverage]);
        hasher.update(&blend_or_cutoff.to_le_bytes());
        let mut fields: Vec<_> = self.parameters.fields().iter().collect();
        fields.sort_unstable_by(|left, right| left.id().cmp(right.id()));
        hasher.update(&(fields.len() as u32).to_le_bytes());
        for field in fields {
            hash_string(&mut hasher, field.id());
            hash_kind(&mut hasher, field.kind());
        }
        let mut textures: Vec<_> = self.textures.iter().collect();
        textures.sort_unstable_by(|left, right| left.id().cmp(right.id()));
        hasher.update(&(textures.len() as u32).to_le_bytes());
        for texture in textures {
            hash_string(&mut hasher, texture.id());
        }
        *hasher.finalize().as_bytes()
    }

    fn compute_binding_digest(&self) -> [u8; 32] {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"nara.material.binding.v1\0");
        hasher.update(&MATERIAL_BIND_GROUP.to_le_bytes());
        hasher.update(&MATERIAL_UNIFORM_BINDING.to_le_bytes());
        hasher.update(&self.parameters.byte_size().to_le_bytes());
        let mut fields: Vec<_> = self.parameters.fields().iter().collect();
        fields.sort_unstable_by_key(|field| field.offset());
        hasher.update(&(fields.len() as u32).to_le_bytes());
        for field in fields {
            hash_string(&mut hasher, field.name());
            hash_kind(&mut hasher, field.kind());
            hasher.update(&field.offset().to_le_bytes());
        }
        let mut textures: Vec<_> = self.textures.iter().collect();
        textures.sort_unstable_by_key(|texture| texture.binding());
        hasher.update(&(textures.len() as u32).to_le_bytes());
        for texture in textures {
            hash_string(&mut hasher, texture.name());
            hasher.update(&texture.binding().to_le_bytes());
        }
        *hasher.finalize().as_bytes()
    }
}

fn hash_kind(hasher: &mut blake3::Hasher, kind: MaterialParameterKind) {
    hasher.update(&[match kind {
        MaterialParameterKind::F32 => 0,
        MaterialParameterKind::I32 => 1,
        MaterialParameterKind::U32 => 2,
        MaterialParameterKind::Vec2 => 3,
        MaterialParameterKind::Vec3 => 4,
        MaterialParameterKind::Vec4 => 5,
    }]);
}
