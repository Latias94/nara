//! Image-based lighting (IBL), environment map resources, specular cubemap atlas,
//! and reflection probe capture baking for Nara's 3D renderer.

mod atlas;
mod baker;
mod cache;
mod capture;
mod environment_map;
mod shader;

pub use cache::{
    AtmosphericEnvironment, CUBE_LAYERS, CacheKey, IblBindings, IblCache, IblSource,
    VIEW_LAYOUT_ENTRIES, max_slots, radiance_descriptor,
};
pub use capture::{CaptureKey, CaptureRequest, CaptureTargets, CaptureWork, FILTERED_CUBE_BYTES};
pub use environment_map::{
    EnvironmentMap, EnvironmentMapError, EnvironmentSettings3d, RadianceMap,
};
