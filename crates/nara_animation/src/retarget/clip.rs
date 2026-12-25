use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};

use crate::clip::sample_time;
use crate::retarget3d::skeleton_bind_pose;
use crate::skeletal_clip::{SkeletalClipAsset, prepose_to_nara_transform};
use crate::{KeyframeValue, PropertyAnimationClip, PropertyPlaybackMode};
use nara_asset::model::SkeletonAsset;
use nara_core::{EntityUuid, Quat};
use nara_reflect::{ComponentFieldPath, ComponentFieldPathSegment, Schema};
use nara_scene::spatial::Transform;

use super::AnimationRetargetError;

/// Binds rotation and translation tracks from an NPAN property clip or a `prepose` `PCLIP`
/// compressed skeletal clip to a skeleton palette.
/// Tracks are absolute poses in the skeleton's parent-joint space. For a model clip whose
/// tracks use intervening nodes, play it with the scene animation plugin on a live model rig.
#[derive(Clone, Debug)]
pub struct SkeletalAnimationClip {
    source: ClipSource,
    pub(super) skeleton: Arc<SkeletonAsset>,
    rest: Vec<Transform>,
}

#[derive(Clone, Debug)]
enum ClipSource {
    Property {
        clip: PropertyAnimationClip,
        tracks: BTreeMap<usize, Vec<(usize, JointField)>>,
    },
    Prepose {
        clip: SkeletalClipAsset,
        mode: PropertyPlaybackMode,
        /// Maps skeleton palette joint index -> PCLIP track index (`None` keeps bind rest).
        joint_to_track: Vec<Option<usize>>,
    },
}

impl SkeletalAnimationClip {
    /// Each target UUID maps to a joint palette index. A `None` key binds owner tracks.
    /// Unbound targets and unrelated properties are ignored. Absent channels use bind values.
    pub fn new(
        clip: PropertyAnimationClip,
        skeleton: Arc<SkeletonAsset>,
        targets: &BTreeMap<Option<EntityUuid>, usize>,
    ) -> Result<Self, AnimationRetargetError> {
        let rest = skeleton_bind_pose(&skeleton, "clip source")?;
        let mut bound_joints = BTreeSet::new();
        for &joint in targets.values() {
            if joint >= rest.len() {
                return Err(AnimationRetargetError::ClipJointOutOfBounds(joint));
            }
            if !bound_joints.insert(joint) {
                return Err(AnimationRetargetError::DuplicateClipJoint(joint));
            }
        }
        let mut tracks: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for (index, track) in clip.tracks().iter().enumerate() {
            if track.component.as_str() != Transform::COMPONENT_ID {
                continue;
            }
            let Some((&joint, field)) = targets
                .get(&track.target_child)
                .zip(JointField::parse(&track.path))
            else {
                continue;
            };
            let mut probe = rest[joint];
            if !field.write(&mut probe, &track.keyframes()[0].value) {
                return Err(AnimationRetargetError::InvalidClipTrack(index));
            }
            tracks.entry(joint).or_default().push((index, field));
        }
        Ok(Self {
            source: ClipSource::Property { clip, tracks },
            skeleton,
            rest,
        })
    }

    /// Binds a validated `prepose` `PCLIP` compressed skeletal clip to `skeleton` in 1:1 joint
    /// order (or pass an explicit `track_to_joint` table via [`Self::from_pclip_mapped`]).
    pub fn from_pclip(
        clip: SkeletalClipAsset,
        skeleton: Arc<SkeletonAsset>,
        mode: PropertyPlaybackMode,
    ) -> Result<Self, AnimationRetargetError> {
        let count = clip.joint_count();
        let mapping: Vec<usize> = (0..count).collect();
        Self::from_pclip_mapped(clip, skeleton, mode, &mapping)
    }

    /// Binds a validated `prepose` `PCLIP` clip where track `t` drives palette joint `track_to_joint[t]`.
    pub fn from_pclip_mapped(
        clip: SkeletalClipAsset,
        skeleton: Arc<SkeletonAsset>,
        mode: PropertyPlaybackMode,
        track_to_joint: &[usize],
    ) -> Result<Self, AnimationRetargetError> {
        let rest = skeleton_bind_pose(&skeleton, "clip source")?;
        if track_to_joint.len() != clip.joint_count() {
            return Err(AnimationRetargetError::PreposeClip(format!(
                "track_to_joint length {} != clip joint count {}",
                track_to_joint.len(),
                clip.joint_count()
            )));
        }
        let mut joint_to_track = vec![None; rest.len()];
        for (track, &joint) in track_to_joint.iter().enumerate() {
            if joint >= rest.len() {
                return Err(AnimationRetargetError::ClipJointOutOfBounds(joint));
            }
            if joint_to_track[joint].replace(track).is_some() {
                return Err(AnimationRetargetError::DuplicateClipJoint(joint));
            }
        }
        Ok(Self {
            source: ClipSource::Prepose {
                clip,
                mode,
                joint_to_track,
            },
            skeleton,
            rest,
        })
    }

    #[must_use]
    pub fn skeleton(&self) -> &SkeletonAsset {
        &self.skeleton
    }

    /// Returns the underlying NPAN property clip when backed by `PropertyAnimationClip`.
    #[must_use]
    pub const fn property_clip(&self) -> Option<&PropertyAnimationClip> {
        match &self.source {
            ClipSource::Property { clip, .. } => Some(clip),
            ClipSource::Prepose { .. } => None,
        }
    }

    /// Returns the underlying `prepose` `PCLIP` asset when backed by a compressed skeletal clip.
    #[must_use]
    pub const fn skeletal_clip(&self) -> Option<&SkeletalClipAsset> {
        match &self.source {
            ClipSource::Prepose { clip, .. } => Some(clip),
            ClipSource::Property { .. } => None,
        }
    }

    /// Total authored clip duration.
    #[must_use]
    pub fn duration(&self) -> Duration {
        match &self.source {
            ClipSource::Property { clip, .. } => clip.duration(),
            ClipSource::Prepose { clip, .. } => {
                Duration::try_from_secs_f64(clip.duration_secs_f64().max(0.0))
                    .unwrap_or(Duration::ZERO)
            }
        }
    }

    /// Playback mode used by `AnimationRetargetSource::PlayingClip`.
    #[must_use]
    pub fn playback_mode(&self) -> PropertyPlaybackMode {
        match &self.source {
            ClipSource::Property { clip, .. } => clip.mode(),
            ClipSource::Prepose { mode, .. } => *mode,
        }
    }

    /// Wraps or clamps `elapsed` according to this clip's playback mode and duration.
    #[must_use]
    pub fn sample_time(&self, elapsed: Duration) -> Duration {
        match &self.source {
            ClipSource::Property { clip, .. } => clip.sample_time(elapsed),
            ClipSource::Prepose { mode, .. } => sample_time(elapsed, self.duration(), *mode),
        }
    }

    pub(super) fn encode_fixed(&self, out: &mut nara_app::FixedBytes<'_>) {
        match &self.source {
            ClipSource::Property { clip, tracks } => {
                out.tag(0);
                out.encoded_bytes(clip.encode_cooked());
                encode_skeleton_and_rest(&self.skeleton, &self.rest, out);
                out.len_prefix(tracks.len());
                for (&joint, joint_tracks) in tracks {
                    out.len_prefix(joint);
                    out.len_prefix(joint_tracks.len());
                    for &(index, field) in joint_tracks {
                        out.len_prefix(index);
                        let axis = match field {
                            JointField::Translation(axis) => {
                                out.tag(0);
                                axis
                            }
                            JointField::Rotation(axis) => {
                                out.tag(1);
                                axis
                            }
                        };
                        out.option(axis, |out, axis| out.len_prefix(axis));
                    }
                }
            }
            ClipSource::Prepose {
                clip,
                mode,
                joint_to_track,
            } => {
                out.tag(1);
                out.bytes(clip.as_bytes());
                out.tag(*mode as u8);
                encode_skeleton_and_rest(&self.skeleton, &self.rest, out);
                out.len_prefix(joint_to_track.len());
                for &track in joint_to_track {
                    out.option(track, |out, t| out.len_prefix(t));
                }
            }
        }
    }

    /// Prepares a single-pass sampler for `time` that parses any underlying `PCLIP` view once
    /// across all queried joints (avoiding per-joint re-validation on hot retarget ticks).
    #[must_use]
    pub(crate) fn sampler(&self, time: Duration) -> SkeletalClipSampler<'_> {
        let time = time.min(self.duration());
        let prepose_view = match &self.source {
            ClipSource::Prepose { clip, .. } => {
                let view = clip.view();
                let sample_t =
                    prepose::sample_time_from_seconds_f64(view.header(), time.as_secs_f64()).ok();
                sample_t.map(|t| (view, t))
            }
            ClipSource::Property { .. } => None,
        };
        SkeletalClipSampler {
            clip: self,
            time,
            prepose_view,
        }
    }

    /// Samples one joint at a clip-relative time in `0..=self.duration()`.
    #[must_use]
    pub fn sample_joint(&self, joint: usize, time: Duration) -> Option<Transform> {
        self.sampler(time).sample_joint(joint)
    }
}

pub(crate) struct SkeletalClipSampler<'a> {
    clip: &'a SkeletalAnimationClip,
    time: Duration,
    prepose_view: Option<(prepose::ClipView<'a>, prepose::SampleTime)>,
}

impl SkeletalClipSampler<'_> {
    pub(crate) fn sample_joint(&self, joint: usize) -> Option<Transform> {
        let mut local = *self.clip.rest.get(joint)?;
        match &self.clip.source {
            ClipSource::Property { clip, tracks } => {
                if let Some(tracks) = tracks.get(&joint) {
                    for &(index, field) in tracks {
                        let value = clip.tracks()[index].sample(self.time);
                        if !field.write(&mut local, value.as_ref()) {
                            return None;
                        }
                    }
                }
            }
            ClipSource::Prepose { joint_to_track, .. } => {
                if let Some(track) = joint_to_track.get(joint).copied().flatten() {
                    let (view, sample_t) = self.prepose_view?;
                    let sampled = view
                        .sample_joint(
                            sample_t,
                            track,
                            Some(crate::skeletal_clip::nara_to_prepose_transform(local)),
                        )
                        .ok()?;
                    local = prepose_to_nara_transform(sampled);
                }
            }
        }
        if !local.rotation.is_finite() || !local.translation.is_finite() {
            return None;
        }
        local.rotation = local.orientation();
        Some(local)
    }
}

fn encode_skeleton_and_rest(
    skeleton: &SkeletonAsset,
    rest: &[Transform],
    out: &mut nara_app::FixedBytes<'_>,
) {
    out.len_prefix(skeleton.joints().len());
    for (joint, bind) in skeleton.joints().iter().zip(rest) {
        out.text(&joint.name);
        out.option(joint.parent, |out, parent| out.u64(parent.into()));
        out.floats(joint.local_transform.to_cols_array());
        out.floats(joint.inverse_bind.to_cols_array());
        out.floats(bind.translation.to_array());
        out.floats(bind.rotation.to_array());
        out.floats(bind.scale.to_array());
    }
}

#[derive(Clone, Copy, Debug)]
enum JointField {
    Translation(Option<usize>),
    Rotation(Option<usize>),
}

impl JointField {
    fn parse(path: &ComponentFieldPath) -> Option<Self> {
        use ComponentFieldPathSegment::Field;
        let [Field(field), rest @ ..] = path.segments() else {
            return None;
        };
        let axis = match rest {
            [] => None,
            [Field(axis)] => Some(match axis.as_str() {
                "x" => 0,
                "y" => 1,
                "z" => 2,
                "w" if field == "rotation" => 3,
                _ => return None,
            }),
            _ => return None,
        };
        match field.as_str() {
            "translation" => Some(Self::Translation(axis)),
            "rotation" => Some(Self::Rotation(axis)),
            _ => None,
        }
    }

    fn write(self, local: &mut Transform, value: &KeyframeValue) -> bool {
        match (self, value) {
            (Self::Translation(None), KeyframeValue::Vec3(value)) => local.translation = *value,
            (Self::Translation(Some(axis)), KeyframeValue::F32(value)) => {
                local.translation[axis] = *value
            }
            (Self::Rotation(None), KeyframeValue::Quat(value)) => local.rotation = *value,
            (Self::Rotation(None), KeyframeValue::Vec4(value)) => {
                local.rotation = Quat::from_array(value.to_array())
            }
            (Self::Rotation(Some(axis)), KeyframeValue::F32(value)) => {
                let mut channels = local.rotation.to_array();
                channels[axis] = *value;
                local.rotation = Quat::from_array(channels);
            }
            _ => return false,
        }
        true
    }
}
