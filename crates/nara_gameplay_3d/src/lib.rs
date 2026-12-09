//! 3D gameplay middleware for cameras, picking, and procedural poses.

#[cfg(feature = "interaction")]
pub mod camera_rig;
#[cfg(feature = "interaction")]
pub mod picking;
pub mod pose;
#[cfg(all(feature = "interaction", feature = "physics"))]
pub use camera_rig::SpringArmCollision3d;
#[cfg(feature = "interaction")]
pub use camera_rig::{
    CameraBrain3d, CameraRig3dPlugin, CameraShake3dState, CameraTarget3d, FlyCamera3d,
    OrbitCameraState3d, SpringArmState3d, VirtualCamera3d,
};
pub use nara_render_data::PoseEntity3d;
#[cfg(feature = "interaction")]
pub use picking::{Pickable3d, PointerPickEvent3d, RayPick3d, RayPick3dPlugin};
pub use pose::{
    BoneSocket, BoneSocketTarget, IkPole3d, LookAtIk3d, POSE_POST_PROCESS_PLUGIN_ID,
    PosePostProcessPlugin, PosePostProcessSet, TwoBoneIk3d,
};
