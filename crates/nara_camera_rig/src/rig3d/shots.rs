use crate::schema_values::{Easing, Projection3d};
use nara_ecs::Component;
use nara_reflect::Schema;
#[cfg(feature = "3d")]
use {
    super::CameraLens3d,
    crate::{CameraBlendState, CameraBlendTransition, CameraTransition},
    nara_core::Affine3A,
    nara_ecs::Entity,
    nara_scene::spatial::Transform3d,
};

#[cfg(feature = "3d")]
type TransitionField = CameraTransition;
#[cfg(not(feature = "3d"))]
type TransitionField = ();

#[cfg(feature = "3d")]
type BrainState = CameraBlendState<CameraShot3d>;
#[cfg(not(feature = "3d"))]
type BrainState = ();

/// A shot described by its world transform and an optional projection override.
#[derive(Debug, Clone, Copy, Component, Schema)]
#[schema(
    id = "nara.VirtualCamera3d",
    version = 1,
    group = "Camera",
    default,
    authoring_initial
)]
#[cfg_attr(feature = "3d", require(Transform3d))]
pub struct VirtualCamera3d {
    pub priority: i32,
    pub enabled: bool,
    pub channel: u32,
    pub projection: Option<Projection3d>,
    /// A positive duration uses this shot's easing. Zero uses the brain's default transition.
    pub blend_duration: f32,
    pub blend_easing: Easing,
    /// Runtime transition override.
    #[schema(skip)]
    pub transition: TransitionField,
}

impl Default for VirtualCamera3d {
    fn default() -> Self {
        Self {
            priority: 0,
            enabled: true,
            channel: 0,
            projection: None,
            blend_duration: 0.0,
            blend_easing: Easing::Linear,
            #[cfg(feature = "3d")]
            transition: CameraTransition::Inherit,
            #[cfg(not(feature = "3d"))]
            transition: (),
        }
    }
}

#[cfg(feature = "3d")]
impl VirtualCamera3d {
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
    id = "nara.CameraBrain3d",
    version = 1,
    group = "Camera",
    default,
    authoring_initial
)]
pub struct CameraBrain3d {
    pub channel: u32,
    pub default_blend_duration: f32,
    pub default_blend_easing: Easing,
    #[schema(skip)]
    #[cfg_attr(not(feature = "3d"), allow(dead_code))]
    state: BrainState,
}

impl Default for CameraBrain3d {
    fn default() -> Self {
        Self::new(0)
    }
}

impl CameraBrain3d {
    #[must_use]
    pub fn new(channel: u32) -> Self {
        Self {
            channel,
            default_blend_duration: 0.25,
            default_blend_easing: Easing::Linear,
            #[cfg(feature = "3d")]
            state: CameraBlendState::default(),
            #[cfg(not(feature = "3d"))]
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

#[cfg(feature = "3d")]
impl CameraBrain3d {
    #[must_use]
    pub const fn active(&self) -> Option<Entity> {
        self.state.active()
    }

    #[must_use]
    pub fn blend_progress(&self) -> f32 {
        self.state.progress()
    }

    #[must_use]
    pub const fn transition(&self) -> Option<CameraBlendTransition<CameraShot3d>> {
        self.state.transition()
    }

    /// Restores priority selection after a timeline cut. Cuts hold their shot until released,
    /// superseded, or the shot becomes ineligible on this channel.
    pub fn clear_timeline_override(&mut self) {
        self.state.clear_timeline_override();
    }

    pub const fn current_shot(&self) -> Option<CameraShot3d> {
        self.state.current()
    }

    pub fn blend_state_mut(&mut self) -> &mut CameraBlendState<CameraShot3d> {
        &mut self.state
    }

    pub(super) fn is_directed_blend(&self) -> bool {
        self.state.is_directed_blend()
    }
}

#[cfg(feature = "3d")]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CameraShot3d {
    pub pose: Affine3A,
    pub projection: Projection3d,
    pub lens: Option<CameraLens3d>,
}

#[cfg(feature = "3d")]
impl CameraShot3d {
    pub const fn new(pose: Affine3A, projection: Projection3d) -> Self {
        Self {
            pose,
            projection,
            lens: None,
        }
    }

    #[must_use]
    pub fn with_lens(mut self, lens: CameraLens3d) -> Self {
        let lens = lens.sanitized();
        self.projection = lens.project(self.projection);
        self.lens = Some(lens);
        self
    }

    pub fn mix(from: Self, to: Self, weight: f32) -> Self {
        if weight.is_nan() || weight <= 0.0 {
            return from;
        }
        if weight >= 1.0 {
            return to;
        }
        Self::mix_in_progress(from, to, weight)
    }

    // CameraBlendState supplies the destination directly on completion. Its eased weight can
    // round to 1.0 while the blend is still active, so hold projection mode and lens presence.
    pub(super) fn mix_in_progress(from: Self, to: Self, weight: f32) -> Self {
        let pose = if weight == 1.0 {
            to.pose
        } else {
            let mut pose = from.pose;
            let translation = from.pose.translation.lerp(to.pose.translation, weight);
            // A sheared hierarchy remains an exact affine shot. For standard TRS cameras,
            // interpolate the rotation on the shortest quaternion arc and retain the scale.
            if let Some((start, end)) =
                Transform3d::try_from_affine(from.pose).zip(Transform3d::try_from_affine(to.pose))
            {
                let scale = start.scale.abs().lerp(end.scale.abs(), weight) * start.scale.signum();
                pose = Affine3A::from_scale_rotation_translation(
                    scale,
                    start.rotation.slerp(end.rotation, weight).normalize(),
                    translation.into(),
                );
            } else {
                pose.translation = translation;
            }
            pose
        };
        let shot = Self::new(
            pose,
            blend_projection(from.projection, to.projection, weight),
        );
        match (from.lens, to.lens) {
            (Some(_), Some(b)) if weight == 1.0 => shot.with_lens(b),
            (Some(a), Some(b)) => shot.with_lens(a.mix(b, weight)),
            (a, b) => Self {
                lens: a.or(b),
                ..shot
            },
        }
    }
}

#[cfg(feature = "3d")]
fn blend_projection(from: Projection3d, to: Projection3d, weight: f32) -> Projection3d {
    use Projection3d::{Orthographic, Perspective};

    let weight = f64::from(weight);
    let lerp = |a, b| f64::from(a) * (1.0 - weight) + f64::from(b) * weight;
    match (from, to) {
        (
            Perspective { fov_y, near, far },
            Perspective {
                fov_y: end_fov,
                near: end_near,
                far: end_far,
            },
        ) => {
            let blended_near = lerp(near, end_near) as f32;
            let far = match (far, end_far) {
                (Some(start), Some(end)) => Some(lerp(start, end) as f32),
                (start, end) => {
                    // Interpolate reciprocal clip span when one shot has an infinite far plane.
                    let inverse_span = |near, far: Option<f32>| {
                        far.map_or(0.0, |far| 1.0 / (f64::from(far) - f64::from(near)))
                    };
                    let inverse = inverse_span(near, start) * (1.0 - weight)
                        + inverse_span(end_near, end) * weight;
                    let far = (f64::from(blended_near) + inverse.recip()) as f32;
                    far.is_finite().then_some(far)
                }
            };
            Perspective {
                fov_y: lerp(fov_y, end_fov) as f32,
                near: blended_near,
                far: far.filter(|&far| far > blended_near),
            }
        }
        (
            Orthographic {
                viewport_height,
                near,
                far,
            },
            Orthographic {
                viewport_height: end_height,
                near: end_near,
                far: end_far,
            },
        ) => {
            let near = lerp(near, end_near) as f32;
            let far = lerp(far, end_far) as f32;
            if far > near {
                Orthographic {
                    viewport_height: lerp(viewport_height, end_height) as f32,
                    near,
                    far,
                }
            } else {
                // At very large distances rounding can collapse a narrow clipping interval.
                from
            }
        }
        // A change of projection mode holds the outgoing lens until the pose blend completes.
        _ => from,
    }
}
