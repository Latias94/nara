use crate::schema_values::{CameraProjection, Easing};
use nara_ecs::Component;
use nara_reflect::Schema;
#[cfg(feature = "runtime")]
use {
    crate::CameraLens,
    crate::{CameraBlendState, CameraBlendTransition, CameraTransition},
    nara_core::Affine3A,
    nara_ecs::Entity,
    nara_scene::spatial::Transform,
};

#[cfg(feature = "runtime")]
type TransitionField = CameraTransition;
#[cfg(not(feature = "runtime"))]
type TransitionField = ();

#[cfg(feature = "runtime")]
/// Reversible director state for a single camera in the same world. Entity references
/// and blend origins retain their identities. The renderer's history token stays live.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct CameraBrainCheckpoint {
    hard_cut: Option<HardCut>,
    fixed_blend: Option<FixedBlend>,
    fixed_blend_generation: u64,
    blend: CameraBlendState<CameraShot>,
    pending: Vec<crate::effects::CameraCut<'static>>,
    kind: Option<ShotKind>,
    incarnation: Option<u64>,
    arm: Option<crate::controls::DirectedArm>,
    endpoint: Option<Affine3A>,
}
#[cfg(feature = "runtime")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HardCut {
    tick: Option<u64>,
    sequence: u64,
    target: Option<Entity>,
}
#[cfg(feature = "runtime")]
#[derive(Debug, Clone, Copy, PartialEq)]
struct FixedBlend {
    source: Option<Entity>,
    occurrence: Option<nara_animation::timeline::TimelineOccurrence>,
    tick: u64,
    target: Entity,
    duration: f32,
    easing: Easing,
}

#[cfg(feature = "runtime")]
#[derive(Debug, Default)]
struct Presented {
    prepared: Option<u64>,
    cut: Option<HardCut>,
    blend: Option<(FixedBlend, f64)>,
}
#[cfg(not(feature = "runtime"))]
type Presented = ();

#[cfg(feature = "runtime")]
type BrainState = CameraBrainCheckpoint;
#[cfg(not(feature = "runtime"))]
type BrainState = ();

#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, nara_reflect::SchemaValue,
)]
pub enum ShotKind {
    #[default]
    #[schema(discriminant = 0)]
    Flat2d,
    #[schema(discriminant = 1)]
    Pbr3d,
}

/// A shot described by its world transform and an optional projection override.
#[derive(Debug, Clone, Copy, Component, Schema)]
#[schema(
    id = "nara.VirtualCamera",
    version = 1,
    group = "Camera",
    default,
    validate = Self::validate_schema,
    authoring_initial
)]
#[cfg_attr(feature = "runtime", require(Transform))]
pub struct VirtualCamera {
    pub kind: ShotKind,
    pub priority: i32,
    pub enabled: bool,
    pub channel: u32,
    pub height: Option<f32>,
    pub zoom: Option<f32>,
    pub projection: Option<CameraProjection>,
    /// A positive duration uses this shot's easing. Zero uses the brain's default transition.
    pub blend_duration: f32,
    pub blend_easing: Easing,
    /// Runtime transition override.
    #[schema(skip)]
    pub transition: TransitionField,
}

impl Default for VirtualCamera {
    fn default() -> Self {
        Self {
            kind: ShotKind::Flat2d,
            priority: 0,
            height: None,
            zoom: None,
            enabled: true,
            channel: 0,
            projection: None,
            blend_duration: 0.0,
            blend_easing: Easing::Linear,
            #[cfg(feature = "runtime")]
            transition: CameraTransition::Inherit,
            #[cfg(not(feature = "runtime"))]
            transition: (),
        }
    }
}

#[cfg(feature = "runtime")]
impl VirtualCamera {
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
    id = "nara.CameraBrain",
    version = 1,
    group = "Camera",
    default,
    authoring_initial
)]
pub struct CameraBrain {
    pub channel: u32,
    pub default_blend_duration: f32,
    pub default_blend_easing: Easing,
    #[schema(skip)]
    #[cfg_attr(not(feature = "runtime"), allow(dead_code))]
    state: BrainState,
    // Receipts for the last displayed transitions, deliberately outside rollback state.
    #[schema(skip)]
    #[cfg_attr(not(feature = "runtime"), allow(dead_code))]
    presented: Presented,
}

impl Clone for CameraBrain {
    fn clone(&self) -> Self {
        Self::new(self.channel)
            .with_default_blend(self.default_blend_duration, self.default_blend_easing)
    }
}
impl Default for CameraBrain {
    fn default() -> Self {
        Self::new(0)
    }
}

impl CameraBrain {
    #[must_use]
    pub fn new(channel: u32) -> Self {
        Self {
            channel,
            default_blend_duration: 0.25,
            default_blend_easing: Easing::Linear,
            #[cfg(feature = "runtime")]
            state: BrainState::default(),
            presented: Default::default(),
            #[cfg(not(feature = "runtime"))]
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

#[cfg(feature = "runtime")]
impl CameraBrain {
    #[must_use]
    pub fn checkpoint(&self) -> CameraBrainCheckpoint {
        self.state.clone()
    }

    /// Replace the entire branch, including queued cuts. Unlike prefab cloning, this
    /// retains the sampled shot and in-flight blend. Restore authored settings separately.
    pub fn restore_checkpoint(&mut self, saved: &CameraBrainCheckpoint) {
        self.state.clone_from(saved);
    }

    #[must_use]
    pub const fn active(&self) -> Option<Entity> {
        self.state.blend.active()
    }

    #[must_use]
    pub fn blend_progress(&self) -> f32 {
        self.state.blend.progress()
    }

    #[must_use]
    pub const fn transition(&self) -> Option<CameraBlendTransition<CameraShot>> {
        self.state.blend.transition()
    }

    /// Restores priority selection after a timeline cut. Cuts hold their shot until released,
    /// superseded, or the shot becomes ineligible on this channel.
    pub fn clear_timeline_override(&mut self) {
        self.state.blend.clear_timeline_override();
        self.state.pending.clear();
    }

    pub const fn current_shot(&self) -> Option<CameraShot> {
        self.state.blend.current()
    }

    pub fn blend_state_mut(&mut self) -> &mut CameraBlendState<CameraShot> {
        &mut self.state.blend
    }

    pub(crate) fn is_directed_blend(&self) -> bool {
        self.state.blend.is_directed_blend()
    }
}

#[cfg(feature = "runtime")]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CameraShot {
    pub pose: ShotPose,
    pub projection: CameraProjection,
    pub lens: Option<CameraLens>,
}

#[cfg(feature = "runtime")]
impl CameraShot {
    pub fn new(pose: impl Into<ShotPose>, projection: CameraProjection) -> Self {
        Self {
            pose: pose.into(),
            projection,
            lens: None,
        }
    }

    #[must_use]
    pub fn with_lens(mut self, lens: CameraLens) -> Self {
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
    pub(crate) fn mix_in_progress(from: Self, to: Self, weight: f32) -> Self {
        let pose = match (from.pose, to.pose) {
            (ShotPose::Flat(a), ShotPose::Flat(b)) => ShotPose::Flat(mix_flat(a, b, weight)),
            (ShotPose::Pbr(a), ShotPose::Pbr(b)) => ShotPose::Pbr(if weight == 1.0 {
                b
            } else {
                let mut pose = a;
                let translation = a.translation.lerp(b.translation, weight);
                // A sheared hierarchy remains an exact affine shot. For standard TRS cameras,
                // interpolate the rotation on the shortest quaternion arc and retain the scale.
                if let Some((start, end)) =
                    Transform::try_from_affine(a).zip(Transform::try_from_affine(b))
                {
                    let scale =
                        start.scale.abs().lerp(end.scale.abs(), weight) * start.scale.signum();
                    pose = Affine3A::from_scale_rotation_translation(
                        scale,
                        start.rotation.slerp(end.rotation, weight).normalize(),
                        translation.into(),
                    );
                } else {
                    pose.translation = translation;
                }
                pose
            }),
            _ => return from,
        };
        let shot = Self::new(
            pose,
            blend_projection(from.projection, to.projection, weight),
        );
        if std::mem::discriminant(&from.projection) != std::mem::discriminant(&to.projection) {
            // The projection mode switches only at completion. Its optics switch with it.
            return Self {
                lens: from.lens,
                ..shot
            };
        }
        let Some(destination) = to.lens else {
            return Self {
                lens: from.lens,
                ..shot
            };
        };
        let source = from.lens.unwrap_or_else(|| match from.projection {
            CameraProjection::Perspective { fov_y, .. } => {
                CameraLens::from_fov_y(fov_y, destination.sensor_height_mm)
            }
            CameraProjection::Orthographic { .. } => CameraLens::default(),
        });
        shot.with_lens(if weight == 1.0 {
            destination
        } else {
            source.mix(destination, weight)
        })
    }
}

#[cfg(feature = "runtime")]
fn blend_projection(from: CameraProjection, to: CameraProjection, weight: f32) -> CameraProjection {
    use CameraProjection::{Orthographic, Perspective};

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
                height,
                zoom,
                near,
                far,
            },
            Orthographic {
                height: end_height,
                zoom: end_zoom,
                near: end_near,
                far: end_far,
            },
        ) => {
            let near = lerp(near, end_near) as f32;
            let far = lerp(far, end_far) as f32;
            if far > near {
                Orthographic {
                    height: lerp(height, end_height) as f32,
                    zoom: lerp(zoom, end_zoom) as f32,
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

impl VirtualCamera {
    pub fn pbr_3d() -> Self {
        Self {
            kind: ShotKind::Pbr3d,
            ..Self::default()
        }
    }
    pub fn validate_schema(&self) -> Result<(), nara_reflect::ComponentCodecError> {
        use nara_reflect::ComponentCodecError as Error;
        if !self.fields_match() {
            return Err(Error::invalid_field(
                "kind",
                "only fields of the selected shot kind",
            ));
        }
        for (key, value) in [("height", self.height), ("zoom", self.zoom)] {
            if value.is_some_and(|v| !v.is_finite() || v <= 0.) {
                return Err(Error::invalid_field(key, "a finite positive value"));
            }
        }
        if let Some(projection) = self.projection {
            let valid = match projection {
                CameraProjection::Perspective { fov_y, near, far } => {
                    fov_y > 0.
                        && fov_y < std::f32::consts::PI
                        && near > 0.
                        && near.is_finite()
                        && far.is_none_or(|f| f.is_finite() && f > near)
                }
                CameraProjection::Orthographic {
                    height,
                    zoom,
                    near,
                    far,
                } => {
                    height > 0.
                        && zoom > 0.
                        && (height / zoom).is_finite()
                        && height / zoom > 0.
                        && near >= 0.
                        && far.is_finite()
                        && far > near
                }
            };
            if !valid {
                return Err(Error::invalid_field(
                    "projection",
                    "valid camera projection",
                ));
            }
        }
        Ok(())
    }
    fn fields_match(&self) -> bool {
        match self.kind {
            ShotKind::Flat2d => self.projection.is_none(),
            ShotKind::Pbr3d => self.height.is_none() && self.zoom.is_none(),
        }
    }
}
#[cfg(feature = "runtime")]
mod solve;
#[cfg(feature = "runtime")]
pub(crate) use solve::*;
#[cfg(feature = "runtime")]
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ShotPose {
    Flat(nara_core::Affine2),
    Pbr(Affine3A),
}
#[cfg(feature = "runtime")]
impl ShotPose {
    pub fn flat(self) -> Option<nara_core::Affine2> {
        if let Self::Flat(v) = self {
            Some(v)
        } else {
            None
        }
    }
    pub fn pbr(self) -> Option<Affine3A> {
        if let Self::Pbr(v) = self {
            Some(v)
        } else {
            None
        }
    }
}
#[cfg(feature = "runtime")]
impl From<Affine3A> for ShotPose {
    fn from(v: Affine3A) -> Self {
        Self::Pbr(v)
    }
}
#[cfg(feature = "runtime")]
impl From<nara_core::Affine2> for ShotPose {
    fn from(v: nara_core::Affine2) -> Self {
        Self::Flat(v)
    }
}

#[cfg(feature = "runtime")]
fn mix_flat(from: nara_core::Affine2, to: nara_core::Affine2, weight: f32) -> nara_core::Affine2 {
    use nara_core::{Affine2, Vec2};
    use std::f32::consts::{PI, TAU};
    if weight == 1.0 {
        return to;
    }
    let angle = |pose: Affine2| pose.matrix2.x_axis.y.atan2(pose.matrix2.x_axis.x);
    let start = angle(from);
    let end = angle(to);
    let turn = (end - start + PI).rem_euclid(TAU) - PI;
    let start_basis = Affine2::from_angle(-start).matrix2 * from.matrix2;
    let end_basis = Affine2::from_angle(-end).matrix2 * to.matrix2;
    // The rotated bases are upper triangular. Hold the reflection sign through the blend so
    // a transition between mirrored and unmirrored cameras cannot become singular.
    let basis = Affine2::from_cols(
        Vec2::X * (start_basis.x_axis.x * (1.0 - weight) + end_basis.x_axis.x * weight),
        Vec2::new(
            start_basis.y_axis.x * (1.0 - weight) + end_basis.y_axis.x * weight,
            (start_basis.y_axis.y.abs() * (1.0 - weight) + end_basis.y_axis.y.abs() * weight)
                .copysign(start_basis.y_axis.y),
        ),
        Vec2::ZERO,
    );
    let rotation = Affine2::from_angle(start + turn * weight);

    Affine2 {
        matrix2: rotation.matrix2 * basis.matrix2,
        translation: from.translation.lerp(to.translation, weight),
    }
}

#[cfg(all(test, feature = "runtime", feature = "3d"))]
#[test]
fn disabled_brain_keeps_solved_endpoint_in_the_shot_domain() {
    use nara_scene::{
        FloatingOrigin3d,
        spatial::{OriginExempt, SpatialPlugin},
    };
    for exempt in [false, true] {
        let mut app = nara_app::App::new();
        app.add_plugins((
            nara_input::InputPlugin,
            SpatialPlugin,
            nara_render_frame::RenderPlugin::default(),
            crate::CameraRigPlugin,
        ))
        .unwrap();
        let w = app.world_mut().unwrap();
        let eye = w
            .spawn((crate::Camera::pbr_3d(), CameraBrain::default()))
            .id();
        let mut shot = w.spawn((VirtualCamera::pbr_3d(), Transform::from_xyz(4100., 0., 0.)));
        if exempt {
            shot.insert(OriginExempt);
        }
        app.update_with_delta(std::time::Duration::ZERO).unwrap();
        let w = app.world_mut().unwrap();
        w.entity_mut(eye).insert(nara_ecs::Disabled);
        w.spawn((FloatingOrigin3d, Transform::from_xyz(4096., 0., 0.)));
        app.step_fixed(std::time::Duration::from_millis(16))
            .unwrap();
        let brain = app.world().get::<CameraBrain>(eye).unwrap();
        assert_eq!(
            brain.state.endpoint.unwrap().translation.x,
            if exempt { 4100. } else { 4. }
        );
    }
}
