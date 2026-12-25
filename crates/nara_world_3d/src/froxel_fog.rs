pub(crate) use nara_render_data_3d::{FogVolume3d, FogVolumeBlend3d, VolumetricFog3d};

mod extraction;
mod pass;

pub use pass::VolumetricFogFeature3d;

/// Maximum number of visible local media injected into a view, nearest first.
pub const MAX_FOG_VOLUMES: usize = 64;
