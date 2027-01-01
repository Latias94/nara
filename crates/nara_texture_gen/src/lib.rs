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

// Grow a non-overlapping expansion with Knuth's TwoSum. Every product of
// two finite f32 inputs is exact in f64. Keep even the lowest components
// until all cancellation has taken place, then round the final estimate.
fn sum_products<const N: usize>(terms: [f64; N]) -> f64 {
    let mut parts = [0.; N];
    let mut len = 0;
    for mut term in terms {
        let mut write = 0;
        for read in 0..len {
            let part = parts[read];
            let sum = term + part;
            let high = sum - term;
            let residual = (term - (sum - high)) + (part - high);
            if residual != 0. {
                parts[write] = residual;
                write += 1;
            }
            term = sum;
        }
        parts[write] = term;
        len = write + 1;
    }
    parts[..len].iter().sum()
}
