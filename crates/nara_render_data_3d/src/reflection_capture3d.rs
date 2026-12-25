use std::sync::atomic::{AtomicU64, Ordering};

use nara_ecs::Component;
use nara_reflect::{ComponentCodecError, Schema, SchemaValue};

use nara_render_data::RenderLayers;

const INITIAL_REFRESH_REVISION: u64 = 1;

/// Selects how a local reflection probe's radiance is produced.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, SchemaValue)]
pub enum ReflectionCaptureMode {
    /// Use the reflection probe's authored environment.
    #[default]
    #[schema(discriminant = 0)]
    Static,
    /// Capture all six faces on the first eligible submission and after each explicit refresh.
    #[schema(discriminant = 1)]
    OnDemand,
    /// Capture this many faces per renderer submission, shared across its targets and views.
    #[schema(discriminant = 2)]
    RealtimeAmortized { faces_per_frame: u32 },
}

/// Capture settings for the reflection probe on the same entity.
/// Dynamic modes use the camera environment until their first complete capture.
#[derive(Clone, Copy, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "nara.ReflectionCapture3d",
    version = 1,
    group = "Lighting",
    default,
    authoring_initial,
    validate = Self::validate_schema
)]
pub struct ReflectionCapture3d {
    pub mode: ReflectionCaptureMode,
    /// Width and height of each face in pixels. Use a power of two from 16 through 256.
    pub resolution: u32,
    /// Positive near clip distance for each face, in world units.
    pub near: f32,
    /// Finite far clip distance for each face, greater than `near`.
    pub far: f32,
    /// Mesh and light layers visible to the capture.
    pub capture_layers: RenderLayers,
    #[schema(skip, default = INITIAL_REFRESH_REVISION)]
    refresh_revision: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ReflectionCaptureError {
    #[error("reflection capture resolution must be a power of two from 16 through 256")]
    Resolution,
    #[error("reflection capture requires finite clip distances with 0 < near < far")]
    ClipPlanes,
    #[error("reflection capture face budget must be from 1 through 6")]
    FaceBudget,
}

impl ReflectionCapture3d {
    #[must_use]
    pub fn new(mode: ReflectionCaptureMode) -> Self {
        Self {
            mode,
            ..Self::default()
        }
    }

    /// Request a fresh capture in either dynamic mode, restarting any partial cube.
    pub fn refresh(&mut self) {
        static NEXT_REFRESH: AtomicU64 = AtomicU64::new(INITIAL_REFRESH_REVISION + 1);
        self.refresh_revision = NEXT_REFRESH.fetch_add(1, Ordering::Relaxed);
    }

    #[must_use]
    pub const fn refresh_revision(&self) -> u64 {
        self.refresh_revision
    }

    pub fn validate(&self) -> Result<(), ReflectionCaptureError> {
        if !(16..=256).contains(&self.resolution) || !self.resolution.is_power_of_two() {
            return Err(ReflectionCaptureError::Resolution);
        }
        if !(self.near.is_finite()
            && self.far.is_finite()
            && 0.0 < self.near
            && self.near < self.far)
        {
            return Err(ReflectionCaptureError::ClipPlanes);
        }
        if let ReflectionCaptureMode::RealtimeAmortized { faces_per_frame } = self.mode
            && !(1..=6).contains(&faces_per_frame)
        {
            return Err(ReflectionCaptureError::FaceBudget);
        }
        Ok(())
    }

    fn validate_schema(&self) -> Result<(), ComponentCodecError> {
        self.validate().map_err(|error| match error {
            ReflectionCaptureError::Resolution => ComponentCodecError::invalid_field(
                "resolution",
                "a power of two from 16 through 256",
            ),
            ReflectionCaptureError::ClipPlanes => ComponentCodecError::invalid_field(
                "far",
                "finite clip distances with 0 < near < far",
            ),
            ReflectionCaptureError::FaceBudget => {
                ComponentCodecError::invalid_field("mode", "a face budget from 1 through 6")
            }
        })
    }
}

impl Default for ReflectionCapture3d {
    fn default() -> Self {
        Self {
            mode: ReflectionCaptureMode::Static,
            resolution: 128,
            near: 0.1,
            far: 100.0,
            capture_layers: RenderLayers::DEFAULT,
            refresh_revision: INITIAL_REFRESH_REVISION,
        }
    }
}
