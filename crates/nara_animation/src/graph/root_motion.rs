use std::{mem, time::Duration};

use nara_core::{EntityUuid, Mat3, Quat, Vec3, Vec4};
use nara_ecs::{Component, DetectChangesMut, Entity, Query, SystemSet, World};
use nara_reflect::{ComponentFieldPath, ComponentFieldPathSegment, ComponentTypeId, Schema};

use crate::{
    KeyframeValue, PropertyPlaybackMode, PropertyTrack,
    player::{TransformField3d, sample_time},
};
use nara_scene::spatial::{ChildOf, Transform};

/// Selects the degrees of freedom extracted from whole root translation and rotation tracks.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RootMotionMode {
    /// Extracts the full rigid displacement and leaves the driven root pose channels in place.
    #[default]
    Full3d,
    /// Extracts XZ displacement and Y-axis twist. The root's local pose keeps vertical motion
    /// and tilt. A separate visual root uses the first clip sample for its XZ and yaw. A root
    /// on the owner preserves its live XZ and yaw so a controller can accumulate the delta.
    /// Writing a nonzero vertical displacement back requires an invertible parent basis.
    PlanarXZAndYaw,
}

/// Extracts root motion and holds the latest animation tick's delta.
///
/// For a descendant root, the current local transforms on the `ChildOf` chain up to the graph
/// owner supply the motion basis. This basis starts below the owner. A root on the owner itself
/// or a mapped root in a separate hierarchy uses the clip's local frame.
/// Descendant extraction uses the authored root orientation as part of its starting frame.
/// A rig with a compensating rotation on the root bone should use clips authored in that frame.
#[derive(Component, Debug, Default, Clone, PartialEq)]
pub struct RootMotion3d {
    root: Option<EntityUuid>,
    mode: RootMotionMode,
    delta: RootMotionDelta,
    pending_fixed: Option<RootMotionDelta>,
}

impl RootMotion3d {
    /// Selects an authored root. `None` selects the entity playing the graph.
    #[must_use]
    pub const fn new(root: Option<EntityUuid>) -> Self {
        Self {
            root,
            mode: RootMotionMode::Full3d,
            delta: RootMotionDelta::IDENTITY,
            pending_fixed: None,
        }
    }

    /// Selects the motion channels to extract. The default is [`RootMotionMode::Full3d`].
    #[must_use]
    pub const fn with_mode(mut self, mode: RootMotionMode) -> Self {
        self.mode = mode;
        self
    }

    /// Returns the configured extraction mode.
    #[must_use]
    pub const fn mode(&self) -> RootMotionMode {
        self.mode
    }

    /// Returns the authored root, or `None` when the graph owner is the root.
    #[must_use]
    pub const fn root(&self) -> Option<EntityUuid> {
        self.root
    }

    /// Returns the most recent delta, or identity after it has been taken.
    #[must_use]
    pub const fn delta(&self) -> RootMotionDelta {
        self.delta
    }

    /// Returns the latest delta and resets it to identity.
    pub fn take_delta(&mut self) -> RootMotionDelta {
        mem::take(&mut self.delta)
    }

    pub(super) fn set_delta(&mut self, delta: RootMotionDelta) {
        self.delta = delta;
    }

    pub(super) fn stage_fixed(&mut self, delta: RootMotionDelta) {
        self.pending_fixed = Some(delta);
    }
}

/// Publishes fixed graph root motion inside [`nara_app::FixedSimSet::RootMotion`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, SystemSet)]
pub struct AnimationRootMotionSet;

pub(crate) fn publish_fixed_root_motion(mut roots: Query<&mut RootMotion3d>) {
    for mut root in &mut roots {
        if let Some(delta) = root.bypass_change_detection().pending_fixed.take()
            && root.delta() != delta
        {
            root.set_delta(delta);
        }
    }
}

/// A rigid displacement expressed in the starting pose's local frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RootMotionDelta {
    pub translation: Vec3,
    pub rotation: Quat,
}

impl RootMotionDelta {
    pub const IDENTITY: Self = Self {
        translation: Vec3::ZERO,
        rotation: Quat::IDENTITY,
    };

    /// Composes unit-rotation deltas in order. `next` starts in the frame reached by `self`.
    #[must_use]
    pub fn then(self, next: Self) -> Self {
        let rotation = self.rotation.as_dquat().normalize();
        let translation = self.translation.as_dvec3() + rotation * next.translation.as_dvec3();
        Self {
            translation: translation.as_vec3(),
            rotation: (rotation * next.rotation.as_dquat()).normalize().as_quat(),
        }
    }
}

impl Default for RootMotionDelta {
    fn default() -> Self {
        Self::IDENTITY
    }
}

type RootTracks<'a> = (Option<&'a PropertyTrack>, Option<&'a PropertyTrack>);

#[derive(Clone, Copy)]
pub(super) struct RootMotionContext {
    root: Entity,
    root_is_owner: bool,
    mode: RootMotionMode,
    frame: ParentFrame,
}

pub(super) struct RootMotionSample {
    pub(super) delta: RootMotionDelta,
    /// Current and reference values in the root transform's local coordinates.
    pub(super) residual_translation: Option<(Vec3, Vec3)>,
    /// Current and reference orientations in the root transform's local coordinates.
    /// Both are yaw-free tilt when a planar root is on the owner.
    pub(super) residual_rotation: Option<(Quat, Quat)>,
}

impl RootMotionContext {
    pub(super) fn new(
        world: &World,
        owner: Entity,
        root: Entity,
        mode: RootMotionMode,
    ) -> Option<Self> {
        world.get_entity(owner).ok()?;
        world.get_entity(root).ok()?;
        let root_is_owner = root == owner;
        let frame = if root_is_owner {
            ParentFrame::IDENTITY
        } else {
            ParentFrame::for_root(world, owner, root)?
        };
        Some(Self {
            root,
            root_is_owner,
            mode,
            frame,
        })
    }

    pub(super) fn root(&self) -> Entity {
        self.root
    }

    pub(super) fn keeps_owner_plane(&self) -> bool {
        self.root_is_owner && self.mode == RootMotionMode::PlanarXZAndYaw
    }

    pub(super) fn extracts_full_pose(
        self,
        target: Entity,
        component: &ComponentTypeId,
        path: &ComponentFieldPath,
    ) -> bool {
        self.mode == RootMotionMode::Full3d
            && target == self.root
            && component.as_str() == Transform::COMPONENT_ID
            && matches!(
                TransformField3d::parse(path),
                Some(TransformField3d::Translation(_) | TransformField3d::Rotation(_))
            )
    }

    pub(super) fn sample(
        &self,
        tracks: RootTracks<'_>,
        duration: Duration,
        playback: PropertyPlaybackMode,
        before: Duration,
        after: Duration,
        mirror: bool,
    ) -> Option<RootMotionSample> {
        let planar = self.mode == RootMotionMode::PlanarXZAndYaw;
        let interval = clip_interval(duration, playback, before, after);
        // Keep the original mirror-after-delta arithmetic for full clip-local motion.
        let mirror_delta = mirror && !planar && self.frame == ParentFrame::IDENTITY;
        let delta = sample_displacement(
            tracks,
            duration,
            interval,
            self.frame,
            planar,
            mirror && !mirror_delta,
        )?;
        let mut sampled = RootMotionSample {
            delta: if mirror_delta {
                mirror_pose(delta)
            } else {
                delta
            },
            residual_translation: None,
            residual_rotation: None,
        };
        if planar {
            let phase = sample_mirrored_pose(tracks, interval.1, mirror)?;
            let reference = sample_mirrored_pose(tracks, Duration::ZERO, mirror)?;
            if tracks.0.is_some() {
                let translation = self
                    .frame
                    .vertical_residual(phase.translation, reference.translation)?;
                sampled.residual_translation = Some((translation, reference.translation));
            }
            if tracks.1.is_some() {
                sampled.residual_rotation = Some(if self.keeps_owner_plane() {
                    // Blend tilt in a common frame before applying the owner's live yaw.
                    (
                        yaw_free_tilt(phase.rotation),
                        yaw_free_tilt(reference.rotation),
                    )
                } else {
                    (
                        self.frame.tilt_residual(phase.rotation, reference.rotation),
                        reference.rotation,
                    )
                });
            }
        }
        Some(sampled)
    }

    /// Samples a `prepose` `PCLIP` Section `[5]` root track through the exact same node playback
    /// mode, `ParentFrame` linear/rotation basis, and `PlanarXZAndYaw` pre-differencing projection
    /// rules as `NPAN` root motion.
    ///
    /// Returns the extracted [`RootMotionDelta`] plus optional planar visual residual
    /// `(vertical_translation_delta, tilt_rotation_delta)` to apply on top of the in-place root
    /// joint when `PlanarXZAndYaw` is active.
    #[cfg(feature = "skeletal-3d")]
    pub(super) fn sample_skeletal(
        &self,
        clip: &crate::SkeletalClipAsset,
        view: &prepose::ClipView<'_>,
        playback: PropertyPlaybackMode,
        before: Duration,
        after: Duration,
        mirror: bool,
    ) -> Option<(RootMotionDelta, Option<(Vec3, Quat)>)> {
        let duration = clip.duration();
        if !clip.has_root_motion() || duration.is_zero() {
            return Some((RootMotionDelta::IDENTITY, None));
        }
        let planar = self.mode == RootMotionMode::PlanarXZAndYaw;
        let interval = clip_interval(duration, playback, before, after);
        let mirror_delta = mirror && !planar && self.frame == ParentFrame::IDENTITY;
        let mirror_samples = mirror && !mirror_delta;

        let is_looping_file = clip.is_looping();
        let sample_raw = |time: Duration| -> Option<RootMotionDelta> {
            let (translation, rotation) = if is_looping_file && time >= duration {
                let (t0, q0) = view.sample_root(prepose::SampleTime::ZERO).ok()?;
                let cycle = view
                    .sample_root_delta(
                        prepose::RootTime::new(0, prepose::SampleTime::ZERO),
                        prepose::RootTime::new(1, prepose::SampleTime::ZERO),
                    )
                    .ok()?;
                let q0_d = q0.as_dquat().normalize();
                let t_end = (t0.as_dvec3() + q0_d * cycle.translation.as_dvec3()).as_vec3();
                let q_end = (q0_d * cycle.rotation.as_dquat().normalize())
                    .normalize()
                    .as_quat();
                (t_end, q_end)
            } else {
                let st = clip.sample_time(time.as_secs_f64()).ok()?;
                view.sample_root(st).ok()?
            };
            if !translation.is_finite() || !rotation.is_finite() || rotation.length_squared() <= 0.0
            {
                return None;
            }
            Some(RootMotionDelta {
                translation,
                rotation: rotation.normalize(),
            })
        };

        let delta = sample_displacement_with(duration, interval, self.frame, planar, |time| {
            let pose = sample_raw(time)?;
            Some(if mirror_samples {
                mirror_pose(pose)
            } else {
                pose
            })
        })?;
        let delta = if mirror_delta {
            mirror_pose(delta)
        } else {
            delta
        };

        let residual = if planar {
            let phase_raw = sample_raw(interval.1)?;
            let ref_raw = sample_raw(Duration::ZERO)?;
            let phase = if mirror {
                mirror_pose(phase_raw)
            } else {
                phase_raw
            };
            let reference = if mirror {
                mirror_pose(ref_raw)
            } else {
                ref_raw
            };
            let vertical_res = self
                .frame
                .vertical_residual(phase.translation, reference.translation)?;
            let vertical_delta = vertical_res - reference.translation;
            let tilt_res = self.frame.tilt_residual(phase.rotation, reference.rotation);
            let tilt_delta = (reference.rotation.conjugate() * tilt_res).normalize();
            Some((vertical_delta, tilt_delta))
        } else {
            None
        };
        Some((delta, residual))
    }
}

pub(super) fn preserve_owner_plane(
    owner: &Transform,
    path: &ComponentFieldPath,
    sample: &mut KeyframeValue,
) {
    use ComponentFieldPathSegment::Field;
    use KeyframeValue as Value;
    let keep_yaw = |rotation: Quat| {
        (yaw(owner.orientation()) * yaw(rotation).conjugate() * rotation).normalize()
    };
    match (path.segments(), sample) {
        ([Field(field)], Value::Vec3(translation)) if field == "translation" => {
            translation.x = owner.translation.x;
            translation.z = owner.translation.z;
        }
        ([Field(field)], Value::Quat(rotation)) if field == "rotation" => {
            *rotation = keep_yaw(*rotation);
        }
        ([Field(field)], Value::Vec4(rotation)) if field == "rotation" => {
            let sampled = Transform {
                rotation: Quat::from_array(rotation.to_array()),
                ..Transform::IDENTITY
            };
            *rotation = Vec4::from(keep_yaw(sampled.orientation()));
        }
        _ => {}
    }
}

#[derive(Clone, Copy, PartialEq)]
struct ParentFrame {
    linear: Mat3,
    rotation_basis: Quat,
    collapsed: bool,
}

impl ParentFrame {
    const IDENTITY: Self = Self {
        linear: Mat3::IDENTITY,
        rotation_basis: Quat::IDENTITY,
        collapsed: false,
    };

    fn for_root(world: &World, owner: Entity, root: Entity) -> Option<Self> {
        let mut cursor = world.get::<ChildOf>(root).map(ChildOf::parent);
        // Brent's cycle detection follows the parent chain without allocating a visited set.
        let mut checkpoint = root;
        let mut stride = 1usize;
        let mut steps = 0;
        let mut linear = Mat3::IDENTITY.as_dmat3();
        let mut rotation_basis = Quat::IDENTITY.as_dquat();
        let mut collapsed = false;
        let mut finite = true;
        while let Some(parent) = cursor {
            if parent == owner {
                let linear = linear.as_mat3();
                return (finite && linear.is_finite()).then_some(Self {
                    linear,
                    rotation_basis: rotation_basis.as_quat(),
                    collapsed,
                });
            }
            if parent == checkpoint {
                return None;
            }
            steps += 1;
            if steps == stride {
                checkpoint = parent;
                stride = stride.saturating_mul(2);
                steps = 0;
            }
            let ancestor = world.get_entity(parent).ok()?;
            cursor = ancestor.get::<ChildOf>().map(ChildOf::parent);
            let Some(local) = ancestor.get::<Transform>() else {
                continue;
            };
            finite &= local.translation.is_finite()
                && local.rotation.is_finite()
                && local.scale.is_finite();
            if !finite {
                // The chain may still terminate outside the rig, where its basis is unused.
                continue;
            }
            let orientation = local.orientation().as_dquat().normalize();
            let scale = local.scale.as_dvec3();
            // A constant parent translation cancels in every displacement and residual.
            for column in [&mut linear.x_axis, &mut linear.y_axis, &mut linear.z_axis] {
                *column = orientation * (scale * *column);
            }
            collapsed |= local.scale.to_array().contains(&0.0);
            rotation_basis =
                (orientation * signed_rotation_basis(local.scale).as_dquat() * rotation_basis)
                    .normalize();
        }
        Some(Self::IDENTITY)
    }

    fn vertical_residual(self, current: Vec3, reference: Vec3) -> Option<Vec3> {
        let linear = self.linear.as_dmat3();
        let difference = current.as_dvec3() - reference.as_dvec3();
        let bob = (linear * difference).y;
        if bob == 0.0 {
            return Some(reference);
        }
        if self.collapsed {
            return None;
        }
        let local_up = linear.try_inverse()?.y_axis;
        let translation = (reference.as_dvec3() + local_up * bob).as_vec3();
        translation.is_finite().then_some(translation)
    }

    fn tilt_residual(self, current: Quat, reference: Quat) -> Quat {
        let current = change_rotation_basis(self.rotation_basis, current);
        let reference = change_rotation_basis(self.rotation_basis, reference);
        let tilt = yaw(current).as_dquat().conjugate() * current.as_dquat();
        let residual = (yaw(reference).as_dquat() * tilt).normalize().as_quat();
        change_rotation_basis(self.rotation_basis.conjugate(), residual)
    }
}

// Rotations transform as axial vectors under a signed orthogonal basis. The sign basis S acts
// on them by det(S) * S, a proper rotation. Scale magnitudes still act on positions.
fn signed_rotation_basis(scale: Vec3) -> Quat {
    let [x, y, z] = scale.to_array().map(|axis| axis < 0.0);
    match (x != y, x != z) {
        (false, false) => Quat::IDENTITY,
        (true, true) => Quat::from_xyzw(1.0, 0.0, 0.0, 0.0),
        (true, false) => Quat::from_xyzw(0.0, 1.0, 0.0, 0.0),
        (false, true) => Quat::from_xyzw(0.0, 0.0, 1.0, 0.0),
    }
}

fn change_rotation_basis(basis: Quat, rotation: Quat) -> Quat {
    if basis == Quat::IDENTITY {
        return rotation;
    }
    let basis = basis.as_dquat().normalize();
    (basis * rotation.as_dquat() * basis.conjugate())
        .normalize()
        .as_quat()
}

fn yaw(rotation: Quat) -> Quat {
    // The projected (y, w) pair is the twist around +Y, including when the forward axis is
    // vertical. A half turn about a horizontal axis has no unique twist. Keep that swing in
    // the pose and choose zero yaw at the singularity, allowing for f32 input precision.
    let (y, w) = (f64::from(rotation.y), f64::from(rotation.w));
    let length = y.hypot(w);
    if length <= f64::from(f32::EPSILON) {
        Quat::IDENTITY
    } else {
        Quat::from_xyzw(0.0, (y / length) as f32, 0.0, (w / length) as f32)
    }
}

pub(super) fn yaw_free_tilt(rotation: Quat) -> Quat {
    let mut tilt = yaw(rotation).as_dquat().conjugate() * rotation.as_dquat();
    // The swing has no Y component. Clear any residue from the rounded twist.
    tilt.y = 0.0;
    tilt.normalize().as_quat()
}

fn sample_displacement(
    tracks: RootTracks<'_>,
    duration: Duration,
    interval: (Duration, Duration, i128),
    frame: ParentFrame,
    planar: bool,
    mirror: bool,
) -> Option<RootMotionDelta> {
    if tracks.0.is_none() && tracks.1.is_none() {
        return Some(RootMotionDelta::IDENTITY);
    }
    sample_displacement_with(duration, interval, frame, planar, |time| {
        sample_mirrored_pose(tracks, time, mirror)
    })
}

fn sample_displacement_with(
    duration: Duration,
    (before_time, after_time, wraps): (Duration, Duration, i128),
    frame: ParentFrame,
    planar: bool,
    mut sample_pose: impl FnMut(Duration) -> Option<RootMotionDelta>,
) -> Option<RootMotionDelta> {
    let linear = (frame.linear != Mat3::IDENTITY).then(|| frame.linear.as_dmat3());
    let mut sample = |time| {
        let pose = sample_pose(time)?;
        let mut position = pose.translation.as_dvec3();
        if let Some(linear) = linear {
            position = linear * position;
        }
        let mut rotation = change_rotation_basis(frame.rotation_basis, pose.rotation);
        if planar {
            position.y = 0.0;
            rotation = yaw(rotation);
        }
        Some((position, rotation))
    };
    // Transport and project absolute samples before composing a loop. Nonuniform scale and
    // planar projection do not distribute over an already composed rigid displacement.
    let (before_translation, before_rotation) = sample(before_time)?;
    if before_time == after_time && wraps == 0 {
        return Some(RootMotionDelta::IDENTITY);
    }
    let (after_translation, after_rotation) = sample(after_time)?;
    let mut translation = after_translation - before_translation;
    let mut rotation = after_rotation.as_dquat();

    if wraps != 0 {
        let (origin, start_rotation) = sample(Duration::ZERO)?;
        let (end, end_rotation) = sample(duration)?;
        let mut cycle_translation = end - origin;
        if start_rotation == end_rotation || start_rotation == -end_rotation {
            // Identical endpoint orientations give a pure translation for each wrap.
            translation += cycle_translation * wraps as f64;
        } else {
            // In coordinates centered at the authored start, the wrap maps the start pose to
            // the end pose. Apply its power to place the final sample in the initial cycle.
            let mut cycle_rotation =
                (end_rotation.as_dquat() * start_rotation.as_dquat().conjugate()).normalize();
            if wraps < 0 {
                cycle_rotation = cycle_rotation.conjugate();
                cycle_translation = cycle_rotation * -cycle_translation;
            }

            let mut position = after_translation - origin;
            let mut remaining = wraps.unsigned_abs();
            loop {
                if remaining & 1 != 0 {
                    position = cycle_translation + cycle_rotation * position;
                    rotation = (cycle_rotation * rotation).normalize();
                }
                remaining >>= 1;
                if remaining == 0 {
                    break;
                }
                cycle_translation += cycle_rotation * cycle_translation;
                cycle_rotation = (cycle_rotation * cycle_rotation).normalize();
            }
            translation = (origin - before_translation) + position;
        }
    }

    let inverse = before_rotation.as_dquat().normalize().conjugate();
    let delta = RootMotionDelta {
        translation: (inverse * translation).as_vec3(),
        rotation: (inverse * rotation).normalize().as_quat(),
    };
    (delta.translation.is_finite() && delta.rotation.is_finite()).then_some(delta)
}

pub(super) fn mirror_rotation(rotation: Quat) -> Quat {
    let [x, y, z, w] = rotation.to_array();
    Quat::from_xyzw(x, -y, -z, w)
}

fn mirror_pose(mut pose: RootMotionDelta) -> RootMotionDelta {
    pose.translation.x = -pose.translation.x;
    pose.rotation = mirror_rotation(pose.rotation);
    pose
}

fn clip_interval(
    duration: Duration,
    mode: PropertyPlaybackMode,
    before: Duration,
    after: Duration,
) -> (Duration, Duration, i128) {
    let length = duration.as_nanos();
    if length == 0 {
        return (Duration::ZERO, Duration::ZERO, 0);
    }
    match mode {
        PropertyPlaybackMode::Once | PropertyPlaybackMode::PingPong => (
            sample_time(before, duration, mode),
            sample_time(after, duration, mode),
            0,
        ),
        PropertyPlaybackMode::Loop => {
            let before = before.as_nanos();
            let after = after.as_nanos();
            // Even Duration::MAX expressed in nanoseconds fits in i128.
            let wraps = (after / length) as i128 - (before / length) as i128;
            (
                Duration::from_nanos_u128(before % length),
                Duration::from_nanos_u128(after % length),
                wraps,
            )
        }
    }
}

fn sample_mirrored_pose(
    (translation, rotation): RootTracks<'_>,
    time: Duration,
    mirror: bool,
) -> Option<RootMotionDelta> {
    let translation = match translation.map(|track| track.sample(time)).as_deref() {
        Some(KeyframeValue::Vec3(value)) if value.is_finite() => *value,
        None => Vec3::ZERO,
        _ => return None,
    };
    let rotation = match rotation.map(|track| track.sample(time)).as_deref() {
        Some(KeyframeValue::Quat(value)) if value.is_finite() && value.length_squared() > 0.0 => {
            *value
        }
        None => Quat::IDENTITY,
        _ => return None,
    };
    let pose = RootMotionDelta {
        translation,
        rotation,
    };
    Some(if mirror { mirror_pose(pose) } else { pose })
}

#[cfg(test)]
#[path = "../../tests/unit/animation/graph/root_motion/tests.rs"]
mod tests;
