use crate::schema_values::Easing;
use nara_ecs::Component;
use nara_reflect::Schema;
#[cfg(feature = "2d")]
use {
    crate::{CameraBlendState, CameraBlendTransition, CameraTransition},
    nara_ecs::Entity,
    nara_render_2d::camera::{Camera2d, CameraShot2d},
    nara_scene::spatial::Transform,
};

#[cfg(feature = "2d")]
type TransitionField = CameraTransition;
#[cfg(not(feature = "2d"))]
type TransitionField = ();

#[cfg(feature = "2d")]
#[derive(Debug, Default)]
pub(super) struct BrainState {
    pub blend: CameraBlendState<CameraShot2d>,
    pub fixed_cuts: Vec<crate::effects::CameraCut<'static>>,
}
#[cfg(not(feature = "2d"))]
type BrainState = ();

/// A shot described by its world transform and optional orthographic lens overrides.
#[derive(Debug, Clone, Copy, Component, Schema)]
#[schema(
    id = "nara.VirtualCamera2d",
    version = 1,
    group = "Camera",
    default,
    authoring_initial
)]
#[cfg_attr(feature = "2d", require(Transform))]
pub struct VirtualCamera2d {
    pub priority: i32,
    pub enabled: bool,
    pub channel: u32,
    pub viewport_height: Option<f32>,
    pub zoom: Option<f32>,
    /// A positive duration uses this shot's easing. Zero uses the brain's default transition.
    pub blend_duration: f32,
    pub blend_easing: Easing,
    /// Runtime transition override.
    #[schema(skip)]
    pub transition: TransitionField,
}

impl Default for VirtualCamera2d {
    fn default() -> Self {
        Self {
            priority: 0,
            enabled: true,
            channel: 0,
            viewport_height: None,
            zoom: None,
            blend_duration: 0.0,
            blend_easing: Easing::Linear,
            #[cfg(feature = "2d")]
            transition: CameraTransition::Inherit,
            #[cfg(not(feature = "2d"))]
            transition: (),
        }
    }
}

#[cfg(feature = "2d")]
impl VirtualCamera2d {
    #[must_use]
    pub fn with_transition(mut self, transition: CameraTransition) -> Self {
        self.transition = transition;
        self
    }
}

/// Directs a physical camera using the highest-priority visible shot on its channel.
/// Equal priorities select the smallest entity ID. The initial priority selection cuts in.
#[derive(Debug, Component, Schema)]
#[schema(
    id = "nara.CameraBrain2d",
    version = 1,
    group = "Camera",
    default,
    authoring_initial
)]
#[cfg_attr(feature = "2d", require(Camera2d))]
pub struct CameraBrain2d {
    pub channel: u32,
    pub default_blend_duration: f32,
    pub default_blend_easing: Easing,
    #[schema(skip)]
    #[cfg_attr(not(feature = "2d"), allow(dead_code))]
    pub(super) state: BrainState,
}

impl Default for CameraBrain2d {
    fn default() -> Self {
        Self::new(0)
    }
}

impl CameraBrain2d {
    #[must_use]
    pub fn new(channel: u32) -> Self {
        Self {
            channel,
            default_blend_duration: 0.25,
            default_blend_easing: Easing::Linear,
            #[cfg(feature = "2d")]
            state: BrainState::default(),
            #[cfg(not(feature = "2d"))]
            state: (),
        }
    }

    #[must_use]
    pub fn with_default_blend(mut self, seconds: f32, easing: Easing) -> Self {
        self.default_blend_duration = seconds;
        self.default_blend_easing = easing;
        self
    }
}

#[cfg(feature = "2d")]
impl CameraBrain2d {
    #[must_use]
    pub const fn active(&self) -> Option<Entity> {
        self.state.blend.active()
    }

    #[must_use]
    pub fn blend_progress(&self) -> f32 {
        self.state.blend.progress()
    }

    #[must_use]
    pub const fn transition(&self) -> Option<CameraBlendTransition<CameraShot2d>> {
        self.state.blend.transition()
    }

    /// Restores priority selection after a timeline cut. Cuts hold their shot until released,
    /// superseded, or the shot becomes ineligible on this channel.
    pub fn clear_timeline_override(&mut self) {
        self.state.blend.clear_timeline_override();
        self.state.fixed_cuts.clear();
    }
}
