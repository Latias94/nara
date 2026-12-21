use crate::{Asset, AssetResolution, AssetSlot, Handle};
#[cfg(feature = "runtime")]
mod resolver;
#[cfg(feature = "runtime")]
pub use resolver::{AssetResolver, AssetSnapshots};
