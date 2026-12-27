pub(crate) use nara_render_data_3d::{FogVolume3d, FogVolumeBlend3d, VolumetricFog3d};

mod extraction;
mod pass;
mod tiles;

pub use pass::{FroxelBindingStats, VolumetricFogFeature3d};

/// Maximum number of visible local media injected into a view, nearest first.
pub const MAX_FOG_VOLUMES: usize = 64;

#[cfg(test)]
#[path = "../tests/unit/froxel.rs"]
mod tests;
