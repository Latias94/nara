//! Per-camera indirect lighting policy and last published per-view outcome.
use nara_ecs::{Component, Resource};
use nara_reflect::{Schema, SchemaValue};
use nara_render_frame::{RenderTarget, RenderViewId};
use std::collections::HashMap;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, SchemaValue)]
pub enum Gi2dSolver {
    #[default]
    #[schema(discriminant = 0)]
    RadianceCascades,
    #[schema(discriminant = 1)]
    Holographic,
}
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, SchemaValue)]
pub enum Gi2dResolutionScale {
    #[default]
    #[schema(discriminant = 0)]
    Half,
    #[schema(discriminant = 1)]
    Full,
}
#[derive(Debug, Clone, Copy, PartialEq, Component, Schema)]
#[schema(
    id = "nara.Gi2dSettings",
    version = 1,
    group = "Lighting",
    default,
    authoring_initial
)]
pub struct Gi2dSettings {
    pub enabled: bool,
    pub solver: Gi2dSolver,
    pub cascade_count: u8,
    pub resolution_scale: Gi2dResolutionScale,
    pub intensity: f32,
    pub max_radiance: f32,
    pub use_normal_direction: bool,
}
impl Default for Gi2dSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            solver: Gi2dSolver::default(),
            cascade_count: 4,
            resolution_scale: Gi2dResolutionScale::default(),
            intensity: 1.,
            max_radiance: 16.,
            use_normal_direction: true,
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, SchemaValue)]
pub enum Gi2dFallbackReason {
    #[schema(discriminant = 0)]
    Disabled,
    #[schema(discriminant = 1)]
    NoCompute,
    #[schema(discriminant = 2)]
    FormatUnsupported,
    #[schema(discriminant = 3)]
    BudgetExceeded,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, SchemaValue)]
pub struct Gi2dViewStatus {
    pub solver: Gi2dSolver,
    /// None when the requested solver is active.
    pub fallback: Option<Gi2dFallbackReason>,
}
#[derive(Debug, Default, Resource)]
pub struct Gi2dStatus {
    pub views: HashMap<(RenderTarget, RenderViewId), Gi2dViewStatus>,
}
