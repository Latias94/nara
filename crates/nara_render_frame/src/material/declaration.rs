use super::MaterialParameterKind;

pub fn validate_id(id: &str, target: &'static str) -> Result<(), MaterialDeclarationError> {
    if id.trim().is_empty() {
        return Err(MaterialDeclarationError::EmptyId { target });
    }
    if id.len() > 128
        || !id.as_bytes()[0].is_ascii_alphanumeric()
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    {
        return Err(MaterialDeclarationError::InvalidId { target });
    }
    Ok(())
}

pub fn validate_name(name: &str, target: &'static str) -> Result<(), MaterialDeclarationError> {
    if name.trim().is_empty() {
        return Err(MaterialDeclarationError::EmptyName { target });
    }
    Ok(())
}

/// A failure to declare a material or to reconstruct or encode material parameters.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum MaterialDeclarationError {
    /// A persistent identity was empty or whitespace-only.
    #[error("{target} requires a nonempty semantic id")]
    EmptyId { target: &'static str },
    /// A semantic identity cannot be represented by the shared persistent field contract.
    #[error(
        "{target} semantic id must be at most 128 ASCII bytes, start with an alphanumeric character and contain only alphanumerics, '.', '_' or '-'"
    )]
    InvalidId { target: &'static str },
    /// A shader symbol was empty or whitespace-only.
    #[error("{target} requires a nonempty shader name")]
    EmptyName { target: &'static str },
    /// Semantic declaration versions start at one.
    #[error("material declaration version must be greater than zero, received {0}")]
    InvalidVersion(u32),
    /// A uniform has no fields or exceeds the supported field count.
    #[error("material uniform has {count} fields; expected 1 through {max}")]
    InvalidParameterCount { count: usize, max: usize },
    /// A uniform has no bytes or exceeds the supported byte size.
    #[error("material uniform has {size} bytes; expected 1 through {max}")]
    InvalidUniformByteSize { size: u64, max: u32 },
    /// Two uniform fields have the same semantic identity.
    #[error("duplicate material parameter id {0}")]
    DuplicateParameterId(String),
    /// Two uniform fields have the same shader member name.
    #[error("duplicate material parameter shader name {0}")]
    DuplicateParameterName(String),
    /// A field's byte offset violates its actual encase alignment.
    #[error("material parameter {id} offset {offset} is not aligned to {alignment} bytes")]
    MisalignedParameter {
        id: String,
        offset: u32,
        alignment: u64,
    },
    /// A field extends beyond the uniform's byte range.
    #[error(
        "material parameter {id} at {offset} with size {size} exceeds uniform size {byte_size}"
    )]
    ParameterOutOfBounds {
        id: String,
        offset: u32,
        size: u64,
        byte_size: u32,
    },
    /// Two fields write intersecting byte ranges.
    #[error("material parameters {first} and {second} overlap")]
    OverlappingParameters { first: String, second: String },
    /// The uniform size violates the maximum actual field alignment.
    #[error("material uniform size {byte_size} is not aligned to {alignment} bytes")]
    MisalignedUniformSize { byte_size: u32, alignment: u64 },
    /// A value map lacks a declared semantic field.
    #[error("missing material parameter {0}")]
    MissingParameter(String),
    /// A value map contains a field absent from the declaration.
    #[error("unknown material parameter {0}")]
    UnknownParameter(String),
    /// A semantic value has the wrong scalar/vector type.
    #[error("material parameter {id} expects {expected:?}, received {actual:?}")]
    ParameterKindMismatch {
        id: String,
        expected: MaterialParameterKind,
        actual: MaterialParameterKind,
    },
    /// A scalar or vector component is NaN or infinite.
    #[error("material parameter {0} must contain only finite values")]
    NonFiniteParameter(String),
    /// A Rust boolean parameter must reconstruct from zero or one.
    #[error("boolean material parameter {0} expects a u32 value of 0 or 1")]
    InvalidBooleanParameter(String),
    /// An encase metadata offset cannot be represented by the public layout.
    #[error("material parameter byte offset {0} exceeds the u32 range")]
    UniformOffsetOverflow(u64),
    /// The real uniform encoder rejected a write.
    #[error("material uniform encoding failed: {0}")]
    UniformEncoding(String),
    /// A material declares too many additional textures.
    #[error("material has {count} textures; at most {max} are supported")]
    TooManyTextures { count: usize, max: usize },
    /// A texture uses the uniform binding or exceeds the texture binding range.
    #[error("material texture {id} binding {binding} must be in 1 through 8")]
    InvalidTextureBinding { id: String, binding: u32 },
    /// Two texture slots have the same semantic identity.
    #[error("duplicate material texture id {0}")]
    DuplicateTextureId(String),
    /// Two texture slots have the same shader global name.
    #[error("duplicate material texture shader name {0}")]
    DuplicateTextureName(String),
    /// Two textures occupy the same binding.
    #[error("duplicate material texture binding {0}")]
    DuplicateTextureBinding(u32),
}
