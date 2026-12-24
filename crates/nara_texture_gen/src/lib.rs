//! Deterministic pure-CPU procedural texture and surface-map generation for Nara (ADR-011).
#![forbid(unsafe_code)]

#[derive(Debug, thiserror::Error)]
pub enum TextureGenError {
    #[error("invalid texture dimensions: {width}x{height}")]
    InvalidDimensions { width: u32, height: u32 },
    #[error("invalid parameter: {0}")]
    InvalidParameter(&'static str),
    #[error("image construction failed: {0}")]
    Image(#[from] nara_asset::image::ImageAssetCreateError),
}
