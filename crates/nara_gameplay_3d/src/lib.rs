//! 3D gameplay middleware for cameras, picking, skeletal poses, and character physics.

#[cfg(all(feature = "physics", feature = "audio"))]
pub mod audio_occlusion;
#[cfg(feature = "interaction")]
pub mod camera_rig;
#[cfg(feature = "interaction")]
pub mod picking;
pub mod pose;
#[cfg(feature = "physics")]
pub mod ragdoll;
mod rebase;
pub mod retarget;
#[cfg(all(feature = "physics", feature = "audio"))]
pub use audio_occlusion::{
    AUDIO_OCCLUSION_3D_PLUGIN_ID, AudioOcclusion3dPlugin, AudioOcclusionProbe3d,
};
#[cfg(all(feature = "interaction", feature = "physics"))]
pub use camera_rig::SpringArmCollision3d;
#[cfg(feature = "interaction")]
pub use camera_rig::{
    CameraBrain3d, CameraRig3dPlugin, CameraShake3dState, CameraTarget3d, FlyCamera3d,
    OrbitCameraState3d, SpringArmState3d, VirtualCamera3d,
};
#[cfg(feature = "physics")]
pub use nara_physics3d::vehicle::{
    RaycastVehicle3d, VehicleInput3d, VehicleWheel3d, VehicleWheelState3d,
};
pub use nara_render_data::PoseEntity3d;
#[cfg(feature = "interaction")]
pub use picking::{Pickable3d, PointerPickEvent3d, RayPick3d, RayPick3dPlugin};
pub use pose::{
    BoneSocket, BoneSocketTarget, FabrikIk3d, IkPole3d, LookAtIk3d, POSE_POST_PROCESS_PLUGIN_ID,
    PosePostProcessPlugin, PosePostProcessSet, SpringBone3d, SpringCollider3d, TwoBoneIk3d,
};
#[cfg(feature = "physics")]
pub use ragdoll::{
    PhysicalBone3d, PhysicalBoneJoint3d, PhysicalBoneShape3d, RAGDOLL_3D_PLUGIN_ID, Ragdoll3d,
    Ragdoll3dPlugin, Ragdoll3dSet, RagdollBodies3d, RagdollMode,
};
pub use retarget::{
    ANIMATION_RETARGET_PLUGIN_ID, AnimationRetarget3d, AnimationRetargetBindFailed,
    AnimationRetargetClock, AnimationRetargetError, AnimationRetargetMap, AnimationRetargetPlugin,
    AnimationRetargetSet, AnimationRetargetSource, BoneRetargetRule, BoundAnimationRetargetMap,
    HumanoidBone, RetargetRootMotion, RetargetTwist, SkeletalAnimationClip,
};

/// Camera rigs, picking, procedural poses, and skeletal animation for 3D games.
pub mod prelude {
    #[cfg(all(feature = "interaction", feature = "physics"))]
    pub use crate::SpringArmCollision3d;
    pub use crate::{
        AnimationRetarget3d, AnimationRetargetBindFailed, AnimationRetargetClock,
        AnimationRetargetError, AnimationRetargetMap, AnimationRetargetPlugin,
        AnimationRetargetSet, AnimationRetargetSource, BoneRetargetRule, BoneSocket,
        BoneSocketTarget, FabrikIk3d, HumanoidBone, IkPole3d, LookAtIk3d, PoseEntity3d,
        PosePostProcessPlugin, PosePostProcessSet, RetargetRootMotion, RetargetTwist,
        SkeletalAnimationClip, SpringBone3d, SpringCollider3d, TwoBoneIk3d,
    };
    #[cfg(all(feature = "physics", feature = "audio"))]
    pub use crate::{AudioOcclusion3dPlugin, AudioOcclusionProbe3d};
    #[cfg(feature = "interaction")]
    pub use crate::{
        CameraBrain3d, CameraRig3dPlugin, CameraShake3dState, CameraTarget3d, FlyCamera3d,
        OrbitCameraState3d, Pickable3d, PointerPickEvent3d, RayPick3d, RayPick3dPlugin,
        SpringArmState3d, VirtualCamera3d,
        camera_rig::{
            CameraShake3d, FlyCameraCommand3d, OrbitCamera3d, OrbitCamera3dExt, SpringArm3d,
            SpringArm3dExt, SpringArmSweep3d,
        },
        picking::{PickPointer3d, PointerPick3d, RayPickHit3d, RayPickQuery3d},
    };
    #[cfg(feature = "physics")]
    pub use crate::{
        PhysicalBone3d, PhysicalBoneJoint3d, PhysicalBoneShape3d, Ragdoll3d, Ragdoll3dPlugin,
        Ragdoll3dSet, RagdollBodies3d, RagdollMode, RaycastVehicle3d, VehicleInput3d,
        VehicleWheel3d, VehicleWheelState3d,
    };
    #[cfg(feature = "interaction")]
    pub use nara_input::InputSeatId;
}
