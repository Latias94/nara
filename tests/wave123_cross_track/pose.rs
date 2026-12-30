//! Presentation-only decorative Prepose -> Afterpose pose chain driven by timeline time.
use std::{f32::consts::FRAC_PI_2, sync::Arc};

use nara_animation::{
    CompiledSkinLayout, SkeletalClipAsset, SkinPoseBuffer3d, afterpose_to_nara_transform,
    build_uncompressed_skeletal_clip,
};
use nara_asset::model::{SkeletonAsset, SkeletonJoint};
use nara_core::{Affine3A, Quat, Vec3};
use nara_scene::spatial::Transform;

pub struct DecorativeRig {
    clip: SkeletalClipAsset,
    layout: Arc<CompiledSkinLayout>,
    buffer: SkinPoseBuffer3d,
}

impl DecorativeRig {
    pub fn new() -> Self {
        let frames: Vec<Vec<Transform>> = (0..=4)
            .map(|i| {
                let angle = (i as f32 / 4.0) * FRAC_PI_2;
                vec![
                    Transform::IDENTITY,
                    Transform {
                        translation: Vec3::Y,
                        rotation: Quat::from_rotation_z(angle),
                        scale: Vec3::ONE,
                    },
                ]
            })
            .collect();
        let clip = build_uncompressed_skeletal_clip(&frames, 1, false).unwrap();
        let skeleton = SkeletonAsset::new(vec![
            SkeletonJoint {
                name: "root".into(),
                parent: None,
                local_transform: Affine3A::IDENTITY,
                inverse_bind: Affine3A::IDENTITY,
            },
            SkeletonJoint {
                name: "arm".into(),
                parent: Some(0),
                local_transform: Affine3A::from_translation(Vec3::Y),
                inverse_bind: Affine3A::from_translation(-Vec3::Y),
            },
        ])
        .unwrap();
        let layout = Arc::new(CompiledSkinLayout::try_from_skeleton(&skeleton).unwrap());
        let buffer = SkinPoseBuffer3d::from_layout(Arc::clone(&layout));
        Self {
            clip,
            layout,
            buffer,
        }
    }

    pub fn evaluate_angle(&mut self, timeline_secs: f32) -> f32 {
        let binding = self
            .layout
            .resolve_clip_binding(self.clip.joint_count())
            .unwrap();
        self.buffer
            .sample_pclip(&self.clip, f64::from(timeline_secs), binding)
            .unwrap();
        let arm_bone = self.layout.palette_bones()[1];
        let local = afterpose_to_nara_transform(self.buffer.pose().local(arm_bone));
        local.rotation.angle_between(Quat::IDENTITY)
    }
}
