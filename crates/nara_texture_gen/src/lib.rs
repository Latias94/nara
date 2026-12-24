//! Deterministic pure-CPU procedural texture and surface-map generation for Nara (ADR-011).
#![forbid(unsafe_code)]

pub mod canvas;
pub mod domain;
pub mod field;
pub mod noise;
pub mod pack;
pub mod sdf;

pub use canvas::{BlendMode2d, Canvas2d};
pub use domain::{MAX_TEXTURE_GEN_DIM, MAX_TEXTURE_GEN_PIXELS, TileDomain, WrapMode};
pub use field::Field2d;
pub use pack::*;

#[derive(Debug, thiserror::Error)]
pub enum TextureGenError {
    #[error("invalid texture dimensions: {width}x{height}")]
    InvalidDimensions { width: u32, height: u32 },
    #[error("invalid parameter: {0}")]
    InvalidParameter(&'static str),
    #[error("texture allocation failed: {0}")]
    Allocation(#[from] std::collections::TryReserveError),
    #[cfg(not(target_family = "wasm"))]
    #[error("could not start a texture worker: {0}")]
    Worker(#[from] std::io::Error),
    #[error("image construction failed: {0}")]
    Image(#[from] nara_asset_formats::image::ImageAssetCreateError),
}
