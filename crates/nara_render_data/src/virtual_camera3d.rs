use crate::{Projection3d, camera_blend::CameraBlendState};
use nara_core::Affine3A;
use nara_ecs::{Component, Entity};
use nara_reflect::Schema;
use nara_scene::{Easing, spatial::Transform3d};
#[cfg(feature = "runtime")]
use {
    crate::{Camera3d, camera_effects::CameraCutReader},
    nara_app::VirtualTime,
    nara_ecs::{Query, Res},
    nara_render_core::ViewportRect,
    nara_scene::{
        Name, SceneMember,
        spatial::{GlobalTransform3d, InheritedVisibility},
    },
};
/// A shot described by its world transform and an optional projection override.
#[derive(Debug, Clone, Copy, Component, Schema)]
#[schema(
    id = "nara.VirtualCamera3d",
    version = 1,
    group = "Camera",
    default,
    authoring_initial
)]
#[require(Transform3d)]
pub struct VirtualCamera3d {
    pub priority: i32,
    pub enabled: bool,
    pub channel: u32,
    pub projection: Option<Projection3d>,
    /// A positive duration uses this shot's easing. Zero uses the brain's default transition.
    pub blend_duration: f32,
    pub blend_easing: Easing,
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
        }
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
#[cfg_attr(feature = "runtime", require(Camera3d))]
pub struct CameraBrain3d {
    pub channel: u32,
    pub default_blend_duration: f32,
    pub default_blend_easing: Easing,
    #[schema(skip)]
    state: CameraBlendState<CameraShot3d>,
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
            state: CameraBlendState::default(),
        }
    }

    #[must_use]
    pub fn with_default_blend(mut self, seconds: f32, easing: Easing) -> Self {
        self.default_blend_duration = seconds;
        self.default_blend_easing = easing;
        self
    }

    #[must_use]
    pub const fn active(&self) -> Option<Entity> {
        self.state.active()
    }

    #[must_use]
    pub fn blend_progress(&self) -> f32 {
        self.state.progress()
    }

    /// Restores priority selection after a timeline cut. Cuts hold their shot until released,
    /// superseded, or the shot becomes ineligible on this channel.
    pub fn clear_timeline_override(&mut self) {
        self.state.clear_timeline_override();
    }

    pub const fn current_shot(&self) -> Option<CameraShot3d> {
        self.state.current()
    }

    #[cfg(feature = "runtime")]
    fn advance(&mut self, shots: &VirtualCameras3d<'_, '_>, fallback: CameraShot3d, delta: f64) {
        let channel = self.channel;
        let live_shot = self.state.timeline_shot(|entity| {
            let item = shots.get(entity).ok()?;
            eligible(item, channel).then_some(item)
        });
        let (chosen, cut) = live_shot.map_or_else(
            || {
                (
                    shots
                        .iter()
                        .filter(|&item| eligible(item, channel))
                        .min_by_key(priority),
                    None,
                )
            },
            |(shot, seconds)| (Some(shot), seconds),
        );
        let (entity, shot) = chosen.map_or((None, fallback), |(entity, settings, global, ..)| {
            let unit_viewport = ViewportRect {
                physical_x: 0,
                physical_y: 0,
                physical_width: 1,
                physical_height: 1,
            };
            let projection = settings
                .projection
                .filter(|projection| {
                    projection
                        .view_mapping(global.matrix(), unit_viewport)
                        .is_some()
                })
                .unwrap_or(fallback.projection);
            (Some(entity), CameraShot3d::new(global.affine(), projection))
        });
        let (duration, easing) = chosen
            .map(|(_, settings, ..)| settings)
            .filter(|settings| settings.blend_duration.is_finite() && settings.blend_duration > 0.0)
            .map_or(
                (self.default_blend_duration, self.default_blend_easing),
                |settings| (settings.blend_duration, settings.blend_easing),
            );
        let retargeted = self.state.retarget(
            entity,
            fallback,
            cut.unwrap_or(duration),
            easing,
            cut.is_some(),
        );
        self.state.advance(
            if retargeted { 0.0 } else { delta },
            shot,
            CameraShot3d::mix,
        );
    }
}

#[cfg(feature = "runtime")]
type Candidate<'a> = (
    Entity,
    &'a VirtualCamera3d,
    &'a GlobalTransform3d,
    &'a InheritedVisibility,
    Option<&'a Name>,
    Option<&'a SceneMember>,
);
#[cfg(feature = "runtime")]
pub(crate) type VirtualCameras3d<'w, 's> = Query<'w, 's, Candidate<'static>>;

#[cfg(feature = "runtime")]
fn eligible((_, settings, global, visibility, ..): Candidate<'_>, channel: u32) -> bool {
    if !(settings.enabled && settings.channel == channel && visibility.get()) {
        return false;
    }
    let pose = global.affine();
    let determinant = pose.matrix3.determinant();
    pose.is_finite() && determinant.is_finite() && determinant != 0.0
}

#[cfg(feature = "runtime")]
fn priority(&(entity, settings, ..): &Candidate<'_>) -> (std::cmp::Reverse<i32>, u64) {
    (std::cmp::Reverse(settings.priority), entity.to_bits())
}

#[cfg(feature = "runtime")]
type BrainCameras<'w, 's> = Query<
    'w,
    's,
    (
        &'static Camera3d,
        &'static GlobalTransform3d,
        &'static InheritedVisibility,
        &'static mut CameraBrain3d,
    ),
>;

#[cfg(feature = "runtime")]
pub fn advance_brains(
    mut brains: BrainCameras,
    shots: VirtualCameras3d,
    mut cuts: CameraCutReader,
    time: Res<VirtualTime>,
) {
    cuts.for_each(|cut| {
        for (_, _, _, mut brain) in &mut brains {
            if let Some((entity, ..)) = shots
                .iter()
                .filter(|&item @ (entity, _, _, _, name, member)| {
                    eligible(item, brain.channel) && cut.matches(entity, name, member)
                })
                .min_by_key(|(entity, ..)| entity.to_bits())
            {
                brain.state.queue_cut(entity, cut.duration());
            }
        }
    });
    for (camera, global, visibility, mut brain) in &mut brains {
        if camera.enabled && visibility.get() {
            let fallback = CameraShot3d::new(global.affine(), camera.projection);
            brain.advance(&shots, fallback, time.delta.as_secs_f64());
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct CameraShot3d {
    pub pose: Affine3A,
    pub projection: Projection3d,
}

impl CameraShot3d {
    pub const fn new(pose: Affine3A, projection: Projection3d) -> Self {
        Self { pose, projection }
    }

    #[cfg(feature = "runtime")]
    fn mix(from: Self, to: Self, weight: f32) -> Self {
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
        Self {
            pose,
            projection: blend_projection(from.projection, to.projection, weight),
        }
    }
}

#[cfg(feature = "runtime")]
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
