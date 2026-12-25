//! Image-based lighting (IBL), environment map resources, specular cubemap atlas,
//! and reflection probe capture baking for Nara's 3D renderer.

mod atlas;
mod baker;
mod cache;
mod capture;
mod environment_map;

pub(super) use cache::{
    AtmosphericEnvironment, CacheKey, IblBindings, IblCache, IblSource, VIEW_LAYOUT_ENTRIES,
    max_slots, radiance_descriptor,
};
#[cfg(all(test, not(target_family = "wasm")))]
pub(super) use capture::FILTERED_CUBE_BYTES;
pub(super) use capture::{CaptureKey, CaptureRequest, CaptureWork};
pub use environment_map::{
    EnvironmentMap, EnvironmentMapError, EnvironmentSettings3d, RadianceMap,
};
