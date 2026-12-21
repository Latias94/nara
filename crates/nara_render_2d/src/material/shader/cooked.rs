//! NS2S v1 stores a fixed header followed by the sprite hook's UTF-8 WGSL.
//! The header contains the magic, version, reserved flags, hook byte length,
//! stock base fingerprint, interface digest, and flat, normal, forward digests.

use std::sync::LazyLock;

#[cfg(feature = "shader-reflect")]
use super::compile_wgsl;
use super::{
    AssembledMaterialShaders, MaterialShaderArtifact, ShaderCompileError, stock_material_bases,
};
use crate::material::{
    Material2dDeclaration,
    sprite_shader_format::{HEADER_BYTES, MAGIC, VERSION, stock_base_fingerprint},
};
#[cfg(feature = "shader-reflect")]
use crate::material::{
    SpriteMaterialAssetError, sprite_asset::sprite_material_declaration,
    sprite_shader_format::encode,
};
use nara_render_core::shader::MAX_SHADER_SOURCE_BYTES;

static STOCK_BASE: LazyLock<[u8; 32]> =
    LazyLock::new(|| stock_base_fingerprint(stock_material_bases()));

const SPRITE_INTERFACE: &[u8; 32] =
    include_bytes!(concat!(env!("OUT_DIR"), "/sprite_shader_fixture.blake3"));

/// Compiles a sprite hook WGSL source and encodes the validated NS2S product for Cook.
///
/// The flat, normal and forward programs are assembled and validated once each.
/// The resulting bytes contain the hook and digests for the stock sprite ABI.
#[cfg(feature = "shader-reflect")]
pub fn encode_cooked_sprite_shader(source: &str) -> Result<Vec<u8>, SpriteMaterialAssetError> {
    let declaration = sprite_material_declaration()?;
    let programs = AssembledMaterialShaders::new(&declaration, source)?;
    let interface = programs.validate(&declaration, compile_wgsl)?;
    check_interface(&interface, SPRITE_INTERFACE)?;
    Ok(encode(source, &STOCK_BASE, &interface, &programs.digests())
        .ok_or(CookedSpriteShaderError::SourceLength)?)
}

pub(in crate::material) fn decode_cooked_sprite_shader(
    declaration: &Material2dDeclaration,
    bytes: &[u8],
) -> Result<MaterialShaderArtifact, CookedSpriteShaderError> {
    decode_with_interface(declaration, bytes, SPRITE_INTERFACE)
}

pub(in crate::material) fn decode_with_interface(
    declaration: &Material2dDeclaration,
    bytes: &[u8],
    expected: &[u8; 32],
) -> Result<MaterialShaderArtifact, CookedSpriteShaderError> {
    let (header, source) = bytes
        .split_first_chunk::<HEADER_BYTES>()
        .ok_or(CookedSpriteShaderError::Header)?;
    if !header.starts_with(MAGIC) {
        return Err(CookedSpriteShaderError::Header);
    }
    let version = u16::from_le_bytes([header[4], header[5]]);
    if version != VERSION {
        return Err(CookedSpriteShaderError::Version(version));
    }
    if header[6..8] != [0; 2] {
        return Err(CookedSpriteShaderError::Reserved);
    }
    let source_len = usize::try_from(u32::from_le_bytes([
        header[8], header[9], header[10], header[11],
    ]))
    .map_err(|_| CookedSpriteShaderError::SourceLength)?;
    if source.len() != source_len || !(1..=MAX_SHADER_SOURCE_BYTES).contains(&source_len) {
        return Err(CookedSpriteShaderError::SourceLength);
    }
    let source = std::str::from_utf8(source)?;
    let ([stock_base, interface, flat, normal, forward], []) = header[12..].as_chunks::<32>()
    else {
        return Err(CookedSpriteShaderError::Header);
    };
    if stock_base != &*STOCK_BASE {
        return Err(CookedSpriteShaderError::StockBase);
    }
    check_interface(interface, expected)?;
    let programs = AssembledMaterialShaders::new(declaration, source)?;
    let digests = programs.digests();
    for ((variant, stored), actual) in [("flat", flat), ("normal", normal), ("forward", forward)]
        .into_iter()
        .zip(digests)
    {
        if *stored != actual {
            return Err(CookedSpriteShaderError::ProgramDigest(variant));
        }
    }
    #[cfg(feature = "shader-reflect")]
    check_interface(&programs.validate(declaration, compile_wgsl)?, expected)?;

    Ok(programs.into_artifact(source, digests[0], *interface))
}

fn check_interface(digest: &[u8; 32], expected: &[u8; 32]) -> Result<(), CookedSpriteShaderError> {
    if digest != expected {
        return Err(CookedSpriteShaderError::InterfaceDigest);
    }
    Ok(())
}

/// A structurally invalid, incompatible, or unvalidated cooked sprite shader.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum CookedSpriteShaderError {
    #[error("invalid NS2S sprite shader header")]
    Header,
    #[error("unsupported NS2S sprite shader version {0}")]
    Version(u16),
    #[error("NS2S sprite shader reserved flags must be zero")]
    Reserved,
    #[error("invalid NS2S sprite shader source length")]
    SourceLength,
    #[error("NS2S sprite shader source is not UTF-8")]
    Utf8(#[from] std::str::Utf8Error),
    #[error("NS2S sprite shader stock base differs from this renderer; recook the asset")]
    StockBase,
    #[error("NS2S sprite shader interface digest differs from the stock sprite ABI")]
    InterfaceDigest,
    #[error("NS2S sprite shader {0} program digest mismatch")]
    ProgramDigest(&'static str),
    #[error(transparent)]
    Shader(#[from] ShaderCompileError),
}

#[cfg(test)]
#[path = "../../../tests/unit/material/shader/cooked.rs"]
mod tests;
