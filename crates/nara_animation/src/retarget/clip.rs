use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};

use crate::retarget3d::skeleton_bind_pose;
use crate::{KeyframeValue, PropertyAnimationClip};
use nara_asset::model::SkeletonAsset;
use nara_core::{EntityUuid, Quat};
use nara_reflect::{ComponentFieldPath, ComponentFieldPathSegment, Schema};
use nara_scene::spatial::Transform3d;

use super::AnimationRetargetError;

/// Binds rotation and translation tracks from an NPAN property clip to a skeleton palette.
/// Tracks are absolute poses in the skeleton's parent-joint space. For a model clip whose
/// tracks use intervening nodes, play it with the scene animation plugin on a live model rig.
#[derive(Clone, Debug)]
pub struct SkeletalAnimationClip {
    clip: PropertyAnimationClip,
    pub(super) skeleton: Arc<SkeletonAsset>,
    rest: Vec<Transform3d>,
    tracks: BTreeMap<usize, Vec<(usize, JointField)>>,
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
            if track.component.as_str() != Transform3d::COMPONENT_ID {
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
            clip,
            skeleton,
            rest,
            tracks,
        })
    }

    #[must_use]
    pub fn skeleton(&self) -> &SkeletonAsset {
        &self.skeleton
    }

    #[must_use]
    pub const fn clip(&self) -> &PropertyAnimationClip {
        &self.clip
    }

    pub(super) fn encode_fixed(&self, out: &mut nara_app::FixedBytes<'_>) {
        out.encoded_bytes(self.clip.encode_cooked());
        out.len_prefix(self.skeleton.joints().len());
        for (joint, bind) in self.skeleton.joints().iter().zip(&self.rest) {
            out.text(&joint.name);
            out.option(joint.parent, |out, parent| out.u64(parent.into()));
            out.floats(joint.local_transform.to_cols_array());
            out.floats(joint.inverse_bind.to_cols_array());
            out.floats(bind.translation.to_array());
            out.floats(bind.rotation.to_array());
            out.floats(bind.scale.to_array());
        }
        out.len_prefix(self.tracks.len());
        for (&joint, tracks) in &self.tracks {
            out.len_prefix(joint);
            out.len_prefix(tracks.len());
            for &(index, field) in tracks {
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

    /// Samples one joint at a clip-relative time in `0..=clip.duration()`.
    #[must_use]
    pub fn sample_joint(&self, joint: usize, time: Duration) -> Option<Transform3d> {
        let mut local = *self.rest.get(joint)?;
        let time = time.min(self.clip.duration());
        if let Some(tracks) = self.tracks.get(&joint) {
            for &(index, field) in tracks {
                let value = self.clip.tracks()[index].sample(time);
                if !field.write(&mut local, value.as_ref()) {
                    return None;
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

    fn write(self, local: &mut Transform3d, value: &KeyframeValue) -> bool {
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
