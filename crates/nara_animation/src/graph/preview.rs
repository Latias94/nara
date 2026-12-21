//! Isolated fixed-step preview. Authoring-only hosts can edit graphs and consume snapshots
//! without pulling the ECS runtime or an application shell into the dependency graph.
use super::{AnimParam, AnimationGraphError, EditableAnimationGraph, StateEditId};
use nara_core::{Affine3A, EntityUuid, Quat, Vec3};
use nara_scene_data::spatial::{RenderOrder2d, Transform};
use std::{collections::BTreeMap, time::Duration};

#[cfg(feature = "runtime")]
mod runtime;
#[cfg(feature = "runtime")]
pub use runtime::*;

#[derive(Clone, Debug, PartialEq)]
pub struct ActiveState {
    pub id: StateEditId,
    pub name: String,
    pub weight: f64,
    pub current: bool,
}
#[derive(Clone, Debug, PartialEq)]
pub struct ActiveTransition {
    pub destination: StateEditId,
    pub progress: f64,
}
#[derive(Clone, Debug, PartialEq)]
pub struct SampleWeight {
    /// Postorder blend node and authored sample index. Weight is local to this blend.
    pub node: usize,
    pub sample: usize,
    pub weight: f64,
}
#[derive(Clone, Debug, PartialEq)]
pub enum MarkerSource {
    Clip { time: Duration },
    Enter(String),
    Exit(String),
}
#[derive(Clone, Debug, PartialEq)]
pub struct PreviewMarker {
    pub timestamp: Duration,
    pub name: String,
    pub source: MarkerSource,
    pub dispatched_to_game: bool,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PreviewPose {
    pub local: Transform,
    pub world: Affine3A,
    pub local_render_order_2d: Option<RenderOrder2d>,
}
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MotionSample {
    pub timestamp: Duration,
    /// World-space displacements for this simulation step.
    pub requested_delta: Vec3,
    pub applied_delta: Vec3,
    pub blocked_delta: Vec3,
    pub cumulative_requested: Vec3,
    pub cumulative_applied: Vec3,
    pub orientation: Quat,
}
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AnimationGraphPreviewSnapshot {
    pub playhead: Duration,
    pub playing: bool,
    /// A clear trigger has value None.
    pub parameters: BTreeMap<String, Option<AnimParam>>,
    pub states: Vec<ActiveState>,
    pub transitions: Vec<ActiveTransition>,
    pub samples: Vec<SampleWeight>,
    pub markers: Vec<PreviewMarker>,
    pub selected_bone: Option<EntityUuid>,
    pub bone_pose: Option<PreviewPose>,
    pub sockets: BTreeMap<String, PreviewPose>,
    pub motion: MotionSample,
    pub trajectory: Vec<MotionSample>,
}
#[derive(Clone, Debug)]
pub enum PreviewCommand {
    Play,
    Pause,
    Step,
    Advance(Duration),
    Scrub(Duration),
    SelectBone(Option<EntityUuid>),
    SetParameter(String, AnimParam),
}
/// The controller can stay independent of the runtime feature. Replacements must be atomic.
pub trait LiveGraphPreview {
    fn snapshot(&self) -> &AnimationGraphPreviewSnapshot;
    fn command(&mut self, command: PreviewCommand) -> Result<(), AnimationGraphError>;
    fn replace_graph(&mut self, graph: &EditableAnimationGraph) -> Result<(), AnimationGraphError>;
}
