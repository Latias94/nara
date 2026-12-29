//! Optional pure-Rust Spine 4.3 runtime bridge for Nara's 2D renderer.
//!
//! Enable `json` or `binary` for parsing with [`LoadLimits`], or supply decoded
//! data to [`SpineAsset::bind`]. Supply missing atlas dimensions with
//! [`SpinePageTextures::with_size`]. Bind a straight or premultiplied texture matching each
//! atlas page. The renderer samples linear RGB, so PMA images must contain
//! RGB premultiplied in linear space. Exported vertex tints are decoded here.
//!
//! Install [`Spine2dPlugin`] and spawn one [`SpinePlayer`] per instance. Players
//! get a dynamic mesh automatically. Removing it leaves animation and sockets
//! active. Queue commands before [`SpineUpdateSet`]
//! and read [`SpineEvent`] and [`SpineFailure`] messages after it. Sample child
//! sockets in the same stage, or sample world poses after spatial propagation.
//! Fixed stepping alone does not checkpoint Spine state for rollback.
#![forbid(unsafe_code)]

pub use spine2d;

mod asset;
mod mesh;
mod player;
mod socket;

pub use asset::*;
pub use mesh::*;
pub use player::*;
pub use socket::*;

#[cfg(test)]
mod tests;
