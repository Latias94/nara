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
use nara_render_core::shader::MAX_SHADER_SOURCE_BYTES;

static STOCK_BASE: LazyLock<[u8; 32]> =
    LazyLock::new(|| stock_base_fingerprint(stock_material_bases()));

use nara_render_data::Material2dProof;

#[cfg(feature = "shader-reflect")]
pub(in crate::material) fn compile_proof(
    declaration: &Material2dDeclaration,
    source: &str,
) -> Result<Material2dProof, ShaderCompileError> {
    let programs = AssembledMaterialShaders::new(declaration, source)?;
    let interface_digest = programs.validate(declaration, compile_wgsl)?;
    Ok(Material2dProof {
        stock_base: *STOCK_BASE,
        interface_digest,
        programs: programs.digests(),
        declaration_digest: declaration.proof_digest(interface_digest),
    })
}

pub(in crate::material) fn verify_proof(
    declaration: &Material2dDeclaration,
    source: &str,
    proof: &Material2dProof,
) -> Result<MaterialShaderArtifact, CookedSpriteShaderError> {
    check_interface(
        &proof.declaration_digest,
        &declaration.proof_digest(proof.interface_digest),
    )?;
    verify_programs(
        declaration,
        source,
        &proof.stock_base,
        &proof.interface_digest,
        proof.programs,
    )
}

/// Embedded combat presets carry the build-time proof alongside the hook.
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
    check_interface(interface, expected)?;
    verify_programs(
        declaration,
        source,
        stock_base,
        interface,
        [*flat, *normal, *forward],
    )
}
fn verify_programs(
    declaration: &Material2dDeclaration,
    source: &str,
    stock_base: &[u8; 32],
    interface: &[u8; 32],
    [flat, normal, forward]: [[u8; 32]; 3],
) -> Result<MaterialShaderArtifact, CookedSpriteShaderError> {
    if stock_base != &*STOCK_BASE {
        return Err(CookedSpriteShaderError::StockBase);
    }
    let programs = AssembledMaterialShaders::new(declaration, source)?;
    let digests = programs.digests();
    for ((variant, stored), actual) in [("flat", flat), ("normal", normal), ("forward", forward)]
        .into_iter()
        .zip(digests)
    {
        if stored != actual {
            return Err(CookedSpriteShaderError::ProgramDigest(variant));
        }
    }
    #[cfg(feature = "shader-reflect")]
    check_interface(&programs.validate(declaration, compile_wgsl)?, interface)?;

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
    #[error("invalid 2D shader header")]
    Header,
    #[error("unsupported 2D shader version {0}")]
    Version(u16),
    #[error("2D shader reserved flags must be zero")]
    Reserved,
    #[error("invalid 2D shader source length")]
    SourceLength,
    #[error("2D shader source is not UTF-8")]
    Utf8(#[from] std::str::Utf8Error),
    #[error("2D shader stock base differs from this renderer; recook the asset")]
    StockBase,
    #[error("2D shader interface digest differs from the stock sprite ABI")]
    InterfaceDigest,
    #[error("2D shader {0} program digest mismatch")]
    ProgramDigest(&'static str),
    #[error(transparent)]
    Shader(#[from] ShaderCompileError),
}

#[cfg(test)]
#[path = "../../../tests/unit/material/shader/cooked.rs"]
mod tests;
